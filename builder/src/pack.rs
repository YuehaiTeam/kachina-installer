use std::path::PathBuf;

use async_compression::tokio::bufread::ZstdEncoder;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use twox_hash::XxHash3_128;

use crate::pack_format::embedded_name::{check_index_name, check_tlv_name, EmbeddedNameError};
use crate::pack_format::{
    get_header_size, normalize_installer_head, preferred_file_hash, strip_pe_signature,
    CLEAR_LAYOUT_HEAD_LEN, LAYOUT_MARKER, TLV_MAGIC,
};
use crate::{
    cli::PackArgs,
    local::get_reader_for_bundle,
    utils::metadata::{InstallerInfo, RepoMetadata},
};

pub struct PackFile {
    pub name: String,
    pub size: usize,
    pub data: Box<dyn AsyncRead + Unpin + Send>,
}

pub struct PackConfig {
    pub config: serde_json::Value,
    pub metadata: Option<RepoMetadata>,
    pub image: Option<Vec<u8>>,
    pub files: Vec<PackFile>,
    pub icon_path: Option<PathBuf>,
    /// 单个小文件合并窗口的上限（字节）：`split` 产出的单个合并 cas 块不超过它。
    pub max_window: u64,
}

pub async fn pack_cli(args: PackArgs) -> Result<(), String> {
    if args.max_window_mib == 0 {
        return Err("--max-window-mib must be greater than 0".to_string());
    }
    let base_bytes;
    let reader: Box<dyn tokio::io::AsyncRead + Unpin + Send> = if let Some(base) = &args.base {
        base_bytes = tokio::fs::read(base)
            .await
            .map_err(|e| format!("Failed to read base {:?}: {e}", base))?;
        Box::new(base_bytes.as_slice())
    } else {
        let reader = get_reader_for_bundle().await;
        if reader.is_err() {
            return Err(format!("Failed to get reader: {:?}", reader.err()));
        }
        Box::new(reader.unwrap())
    };
    let config = tokio::fs::read(&args.config).await;
    if config.is_err() {
        return Err(format!(
            "Failed to read config {:?} : {:?}",
            args.config,
            config.err()
        ));
    }
    let config = config.unwrap();
    let config = serde_json::from_slice(&config);
    if config.is_err() {
        return Err(format!("Failed to parse config: {:?}", config.err()));
    }
    let config = config.unwrap();
    let metadata = if let Some(metadata) = args.metadata {
        let metadataf = tokio::fs::read(&metadata).await;
        if metadataf.is_err() {
            return Err(format!(
                "Failed to read metadata {:?} : {:?}",
                metadata,
                metadataf.err()
            ));
        }
        let metadataf = metadataf.unwrap();
        let json = serde_json::from_slice::<RepoMetadata>(&metadataf);
        if json.is_err() {
            return Err(format!("Failed to parse metadata: {:?}", json.err()));
        }
        Some(json.unwrap())
    } else {
        None
    };
    let image = if let Some(image) = args.image {
        let raw = tokio::fs::read(&image)
            .await
            .map_err(|e| format!("Failed to read image {:?}: {e}", image))?;
        let data = prepare_theme_bytes(raw)
            .await
            .map_err(|e| format!("Failed to compress image {:?}: {e}", image))?;
        Some(data)
    } else {
        None
    };
    let data_dir = args.data_dir;
    let mut files = vec![];
    if let Some(data_dir) = data_dir {
        if let Some(metadata) = metadata.as_ref() {
            if !metadata.hashed.is_empty() {
                for file in metadata.hashed.iter() {
                    let Some(hash) = preferred_file_hash(&file.md5, &file.xxh) else {
                        return Err(format!("No hash found for file: {:?}", file.file_name));
                    };
                    if files.iter().any(|x: &PackFile| x.name == *hash) {
                        continue;
                    }
                    let path = data_dir.join(hash);
                    let size = tokio::fs::metadata(&path).await.unwrap().len() as usize;
                    let f = tokio::fs::File::open(path).await;
                    if f.is_err() {
                        return Err(format!("Failed to open file {}: {:?}", hash, f.err()));
                    }
                    let data = Box::new(f.unwrap()) as Box<dyn AsyncRead + Unpin + Send>;
                    files.push(PackFile {
                        name: hash.clone(),
                        size,
                        data,
                    });
                }
            }
            if !metadata.patches.is_empty() {
                for patch in metadata.patches.iter() {
                    let Some(from_hash) = preferred_file_hash(&patch.from.md5, &patch.from.xxh)
                    else {
                        return Err(format!("No hash found for patch: {:?}", patch.file_name));
                    };
                    let Some(to_hash) = preferred_file_hash(&patch.to.md5, &patch.to.xxh) else {
                        return Err(format!("No hash found for patch: {:?}", patch.file_name));
                    };
                    let patch_fn = format!("{from_hash}_{to_hash}");
                    if files.iter().any(|x: &PackFile| x.name == *patch_fn) {
                        continue;
                    }
                    let path = data_dir.join(&patch_fn);
                    let size = tokio::fs::metadata(&path).await.unwrap().len() as usize;
                    let f = tokio::fs::File::open(path).await;
                    if f.is_err() {
                        return Err(format!("Failed to open file {}: {:?}", patch_fn, f.err()));
                    }
                    let data = Box::new(f.unwrap()) as Box<dyn AsyncRead + Unpin + Send>;
                    files.push(PackFile {
                        name: patch_fn,
                        size,
                        data,
                    });
                }
            }
        } else {
            // if no metadata set, just pack all files without '_'
            let entries = tokio::fs::read_dir(data_dir).await;
            if entries.is_err() {
                return Err(format!("Failed to read data dir: {:?}", entries.err()));
            }
            let mut entries = entries.unwrap();
            while let Some(entry) = entries.next_entry().await.unwrap() {
                let path = entry.path();
                let name = path.file_name().unwrap().to_str().unwrap().to_string();
                // ignore if name includes '_'
                if name.contains('_') {
                    continue;
                }
                let size = tokio::fs::metadata(&path).await.unwrap().len() as usize;
                let f = tokio::fs::File::open(path).await;
                if f.is_err() {
                    return Err(format!("Failed to open file {}: {:?}", name, f.err()));
                }
                let data = Box::new(f.unwrap()) as Box<dyn AsyncRead + Unpin + Send>;
                files.push(PackFile { name, size, data });
            }
        }
    }
    let config = PackConfig {
        config,
        metadata,
        image,
        files,
        icon_path: args.icon,
        max_window: args.max_window_mib * 1024 * 1024,
    };
    validate_pack_names(&config).map_err(|err| err.to_string())?;
    // 先写到输出旁的临时文件，全部成功后 rename 覆盖目标：
    // 打包中途失败（如 --base 不是合法 PE）不得破坏已存在的 installer。
    let tmp_output = args.output.with_extension(format!(
        "kachina-tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let output = tokio::fs::File::create(&tmp_output)
        .await
        .map_err(|err| format!("Failed to create output {:?}: {err}", tmp_output))?;
    println!(
        "Packing: metadata: {:?}, image: {:?}, files: {}",
        config.metadata.is_some(),
        config.image.is_some(),
        config.files.len()
    );
    let result = pack(reader, output, config).await;
    if result.is_err() {
        // a half-written installer must not be mistaken for a build output
        let _ = tokio::fs::remove_file(&tmp_output).await;
        return result;
    }
    if let Err(err) = tokio::fs::rename(&tmp_output, &args.output).await {
        // rename 失败（如目标被运行中的进程占用）时清掉已写完的临时安装包，
        // 否则每次重试都遗留一份完整副本。
        let _ = tokio::fs::remove_file(&tmp_output).await;
        return Err(format!(
            "Failed to move {:?} to {:?}: {err}",
            tmp_output, args.output
        ));
    }
    Ok(())
}

pub async fn pack(
    mut base: impl AsyncRead + std::marker::Unpin,
    mut output: impl AsyncWrite + std::marker::Unpin,
    mut config: PackConfig,
) -> Result<(), String> {
    if let Err(err) = validate_pack_names(&config) {
        return Err(format!("{err}"));
    }
    println!("Generating exe with version info...");
    let tmppath = std::env::temp_dir().join(format!(
        "kachina_installer_tmp_{}_{}.exe",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let mut tmpfile = tokio::fs::File::create(&tmppath).await.unwrap();
    tokio::io::copy(&mut base, &mut tmpfile).await.unwrap();
    tmpfile.sync_all().await.unwrap();
    tmpfile.shutdown().await.unwrap();
    drop(tmpfile);
    let tmp_len = tokio::fs::metadata(&tmppath).await.unwrap().len();
    let unwrapped_config = config.config.as_object().unwrap();
    let title = unwrapped_config
        .get("windowTitle")
        .unwrap()
        .as_str()
        .unwrap();
    let product = unwrapped_config.get("appName").unwrap().as_str().unwrap();

    // 图标路径不存在时警告并沿用 base 原图标，不中止打包
    let icon = config.icon_path.as_deref().filter(|p| {
        let exists = p.exists();
        if !exists {
            eprintln!("Warning: Icon file not found: {:?}", p);
        }
        exists
    });
    if let Err(e) = crate::pe_res::update_pe_resources(
        &tmppath,
        &[("FileDescription", title), ("ProductName", product)],
        icon,
        false,
    ) {
        let _ = tokio::fs::remove_file(&tmppath).await;
        return Err(format!(
            "editpe update {} ({} bytes): {e}",
            tmppath.display(),
            tmp_len
        ));
    }
    println!("Reading base...");
    let mut base_data = vec![];
    // read tmp file
    let mut tmpfile = tokio::fs::File::open(tmppath.clone()).await.unwrap();
    tokio::io::copy(&mut tmpfile, &mut base_data).await.unwrap();
    // close tmp file
    tmpfile.shutdown().await.unwrap();
    drop(tmpfile);
    // remove tmp file
    tokio::fs::remove_file(tmppath).await.unwrap();
    // editpe 重写资源后可能遗留旧 CheckSum、安全目录或尾部签名表，写出前统一剥离为干净无签名 PE。
    strip_pe_signature(&mut base_data);

    // packing_info 为空时不参与分类排序（避免按 [0]..=[4] 打印时越界）。
    let packing_info_clone = config
        .metadata
        .as_ref()
        .map(|m| m.packing_info.clone())
        .filter(|p| !p.is_empty());

    let mut files = config.files;
    // 使用打包优化信息进行智能排序：桶序 [1,2,3,0,4]，
    // 未变小文件 → 变化小文件 → 小补丁 → 大文件 → 大补丁。
    files.sort_by_key(|file| get_file_pack_priority(&file.name, packing_info_clone.as_ref()));
    if let Some(ref packing_info) = packing_info_clone {
        println!("Packing order optimization enabled:");
        println!("  Large files: {}", packing_info[0].len());
        println!("  Unchanged small files: {}", packing_info[1].len());
        println!("  Changed small files: {}", packing_info[2].len());
        println!("  Small patches: {}", packing_info[3].len());
        println!("  Large patches: {}", packing_info[4].len());
        if let Some(metadata) = config.metadata.as_mut() {
            let hint = split_hint(&files, packing_info, config.max_window);
            println!("  Merge windows: {}", hint.len());
            metadata.data_split_hint = Some(hint);
        }
    }

    let expected_installer = (!files.is_empty())
        .then(|| config.metadata.as_ref().and_then(|m| m.installer.clone()))
        .flatten();

    let metadata_bytes = if let Some(metadata) = config.metadata {
        println!("Writing metadata...");
        Some(embed_metadata_bytes(metadata))
    } else {
        None
    };
    println!("Generating index...");
    config.config.sort_all_objects();
    let config_bytes = serde_json::to_string(&config.config).unwrap();
    // name size offset
    let mut index: Vec<(String, u32, u32)> = vec![];
    // insert config to index
    let mut current_offset = 0;
    index.push((
        "\0CONFIG".to_string(),
        config_bytes.len() as u32,
        get_header_size("\0CONFIG") as u32,
    ));
    current_offset += config_bytes.len() + get_header_size("\0CONFIG");
    // insert image to index
    if let Some(img) = config.image.as_ref() {
        let offset = current_offset + get_header_size("\0IMAGE");
        index.push(("\0IMAGE".to_string(), img.len() as u32, offset as u32));
        current_offset = offset + img.len();
    }
    // insert metadata to index
    if let Some(metadata_bytes) = metadata_bytes.as_ref() {
        let offset = current_offset + get_header_size("\0META");
        index.push((
            "\0META".to_string(),
            metadata_bytes.len() as u32,
            offset as u32,
        ));
        current_offset = offset + metadata_bytes.len();
    }

    for file in files.iter_mut() {
        let name = file.name.clone();
        let size = file.size;
        let offset: usize = current_offset + get_header_size(&name);
        index.push((name, size as u32, offset as u32));
        current_offset = offset + size;
    }
    let index_len = match index_to_bin(&index) {
        Ok(bytes) => bytes.len() + get_header_size("\0INDEX"),
        Err(err) => {
            return Err(format!("{err}"));
        }
    };
    // add index_len to offset
    for (name, _size, offset) in index.iter_mut() {
        // index is after config and image
        if name == "\0CONFIG" || name == "\0IMAGE" {
            continue;
        }
        *offset += index_len as u32;
    }
    // write pre-index to pe header
    let index_pre = if !files.is_empty() {
        gen_index_header(
            base_data.len() as u32,
            (config_bytes.len() + get_header_size("\0CONFIG")) as u32,
            if let Some(img) = config.image.as_ref() {
                (img.len() + get_header_size("\0IMAGE")) as u32
            } else {
                0
            },
            index_len as u32,
            if let Some(metadata_bytes) = metadata_bytes.as_ref() {
                (metadata_bytes.len() + get_header_size("\0META")) as u32
            } else {
                0
            },
        )
    } else {
        gen_index_header(0, 0, 0, 0, 0)
    };
    // replace 'This program cannot be run in DOS mode' in pe header to index_pre
    let pe_str_offset = base_data.iter().position(|x| *x == 0x54).unwrap();
    let pe_str = &mut base_data[pe_str_offset..pe_str_offset + index_pre.len()];
    // check if pe_str is really 'This program cannot be run in DOS mode'
    let pe_string = std::str::from_utf8_mut(pe_str).unwrap();
    if pe_string != "This program cannot be run in DOS mode" {
        return Err(format!("Failed to find pe string: {pe_string:?}"));
    }
    pe_str.copy_from_slice(&index_pre);

    let config_bytes = config_bytes.as_bytes();
    let config_len = u32::try_from(config_bytes.len()).map_err(|_| {
        format!(
            "\\0CONFIG is {} bytes, over the 4 GiB an entry can hold",
            config_bytes.len()
        )
    })?;
    let config_header = encode_tlv_header("\0CONFIG", config_len)
        .map_err(|e| format!("Failed to encode config header: {e}"))?;
    let image_header = if let Some(image_bytes) = config.image.as_deref() {
        let image_len = u32::try_from(image_bytes.len()).map_err(|_| {
            format!(
                "\\0IMAGE is {} bytes, over the 4 GiB an entry can hold",
                image_bytes.len()
            )
        })?;
        Some(
            encode_tlv_header("\0IMAGE", image_len)
                .map_err(|e| format!("Failed to encode image header: {e}"))?,
        )
    } else {
        None
    };

    if let Some(expected) = expected_installer.as_ref() {
        if let (Some(img_hdr), Some(img_bytes)) = (image_header.as_deref(), config.image.as_deref())
        {
            verify_installer_head(
                &[&base_data, &config_header, config_bytes, img_hdr, img_bytes],
                expected,
            )?;
        } else {
            verify_installer_head(&[&base_data, &config_header, config_bytes], expected)?;
        }
    }

    // copy base to output, not closing output file
    println!("Writing base...");
    output.write_all(&base_data).await.unwrap();
    // write config
    println!("Writing config...");
    let res = output.write_all(&config_header).await;
    if res.is_err() {
        return Err(format!("Failed to write header: {:?}", res.err()));
    }
    let res = output.write_all(config_bytes).await;
    if res.is_err() {
        return Err(format!("Failed to write config: {:?}", res.err()));
    }
    // if theme exists, write theme
    if let (Some(img_hdr), Some(img_bytes)) = (image_header.as_deref(), config.image.as_deref()) {
        println!("Writing image...");
        if let Err(err) = output.write_all(img_hdr).await {
            return Err(format!("Failed to write image: {:?}", err));
        }
        if let Err(err) = output.write_all(img_bytes).await {
            return Err(format!("Failed to write image: {:?}", err));
        }
    }
    if !files.is_empty() {
        // write index
        println!("Writing index...");
        let index_bytes = match index_to_bin(&index) {
            Ok(bytes) => bytes,
            Err(err) => {
                return Err(format!("{err}"));
            }
        };
        write_header(&mut output, "\0INDEX", index_bytes.len() as u32)
            .await
            .unwrap();

        output.write_all(&index_bytes).await.unwrap();
    }
    // if metadata exists, write metadata
    if let Some(metadata_bytes) = metadata_bytes {
        let res = write_header(&mut output, "\0META", metadata_bytes.len() as u32).await;
        if res.is_err() {
            return Err(format!("Failed to write header: {:?}", res.err()));
        }
        let res = output.write_all(&metadata_bytes).await;
        if res.is_err() {
            return Err(format!("Failed to write metadata: {:?}", res.err()));
        }
    }
    // write files
    for file in files.iter_mut() {
        println!("Writing file: {}", file.name);
        let res = write_file(&mut output, file).await;
        if res.is_err() {
            return Err(format!(
                "Failed to write file {}: {:?}",
                file.name,
                res.err()
            ));
        }
    }
    // flush
    println!("Finalizing...");
    let res = output.flush().await;
    if res.is_err() {
        return Err(format!("Failed to flush: {:?}", res.err()));
    }
    println!("Done");
    Ok(())
}

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

fn should_compress_theme(raw: &[u8]) -> bool {
    if raw.is_empty()
        || raw.starts_with(&ZSTD_MAGIC)
        || (raw.len() >= 12 && &raw[0..4] == b"RIFF" && &raw[8..12] == b"WEBP")
        || raw.starts_with(&PNG_MAGIC)
        || raw.starts_with(&[0xFF, 0xD8, 0xFF])
        || raw.starts_with(b"GIF87a")
        || raw.starts_with(b"GIF89a")
    {
        return false;
    }
    !raw.contains(&0) && std::str::from_utf8(raw).is_ok()
}

/// Compress text themes (CSS/HTML) with zstd when smaller; leave images,
/// existing zstd frames, and incompressible inputs untouched.
async fn prepare_theme_bytes(raw: Vec<u8>) -> Result<Vec<u8>, tokio::io::Error> {
    if !should_compress_theme(&raw) {
        return Ok(raw);
    }
    let mut encoder = ZstdEncoder::with_quality(raw.as_slice(), async_compression::Level::Best);
    let mut compressed = Vec::new();
    tokio::io::copy(&mut encoder, &mut compressed).await?;
    if compressed.len() < raw.len() {
        Ok(compressed)
    } else {
        Ok(raw)
    }
}

fn validate_pack_names(config: &PackConfig) -> Result<(), EmbeddedNameError> {
    for file in &config.files {
        check_tlv_name(&file.name)?;
        check_index_name(&file.name)?;
    }
    Ok(())
}

/// 按客户端 `normalize_installer_head` 相同口径校验安装包头区 `[0..installer_end]`：
/// 先汇总各切片总长度核对 `size`，再将前 `CLEAR_LAYOUT_HEAD_LEN` 字节在栈上清零布局字段、
/// PE `CheckSum` 与安全目录项后按需计算 `xxh`（小写 `{:x}`）与 `md5`（小写 hex）并比对。
pub(crate) fn verify_installer_head(
    parts: &[&[u8]],
    expected: &InstallerInfo,
) -> Result<(), String> {
    let total_len: u64 = parts.iter().map(|p| p.len() as u64).sum();
    if total_len != expected.size {
        return Err(format!(
            "metadata.installer size mismatch: expected {}, got {total_len}",
            expected.size
        ));
    }
    if expected.xxh.is_none() && expected.md5.is_none() {
        return Ok(());
    }

    let mut head = [0u8; CLEAR_LAYOUT_HEAD_LEN];
    let mut head_len = 0usize;
    let mut tail_part_idx = parts.len();
    let mut tail_offset = 0usize;
    for (idx, part) in parts.iter().enumerate() {
        let take = (CLEAR_LAYOUT_HEAD_LEN - head_len).min(part.len());
        head[head_len..head_len + take].copy_from_slice(&part[..take]);
        head_len += take;
        if head_len == CLEAR_LAYOUT_HEAD_LEN {
            tail_part_idx = idx;
            tail_offset = take;
            break;
        }
    }
    normalize_installer_head(&mut head[..head_len]);

    let mut xxh = expected.xxh.is_some().then(XxHash3_128::new);
    let mut md5 = expected.md5.is_some().then(chksum_md5::MD5::new);
    let mut feed = |bytes: &[u8]| {
        if let Some(h) = &mut xxh {
            h.write(bytes);
        }
        if let Some(h) = &mut md5 {
            h.update(bytes);
        }
    };
    feed(&head[..head_len]);
    if tail_part_idx < parts.len() {
        let rest = &parts[tail_part_idx][tail_offset..];
        if !rest.is_empty() {
            feed(rest);
        }
        for part in &parts[tail_part_idx + 1..] {
            if !part.is_empty() {
                feed(part);
            }
        }
    }

    if let (Some(expected_xxh), Some(hasher)) = (expected.xxh.as_deref(), xxh) {
        let actual = format!("{:x}", hasher.finish_128());
        if actual != expected_xxh {
            return Err(format!(
                "metadata.installer xxh mismatch: expected {expected_xxh}, got {actual}"
            ));
        }
    }
    if let (Some(expected_md5), Some(hasher)) = (expected.md5.as_deref(), md5) {
        let actual = hasher.digest().to_hex_lowercase();
        if actual != expected_md5 {
            return Err(format!(
                "metadata.installer md5 mismatch: expected {expected_md5}, got {actual}"
            ));
        }
    }
    Ok(())
}

fn encode_tlv_header(name: &str, size: u32) -> Result<Vec<u8>, tokio::io::Error> {
    check_tlv_name(name).map_err(|err| {
        tokio::io::Error::new(tokio::io::ErrorKind::InvalidInput, err.to_string())
    })?;
    let name = name.as_bytes();
    let namelen = u16::try_from(name.len()).map_err(|_| {
        tokio::io::Error::new(
            tokio::io::ErrorKind::InvalidInput,
            format!(
                "embedded name is {} bytes, limit is {}",
                name.len(),
                u16::MAX
            ),
        )
    })?;
    let mut header = Vec::with_capacity(TLV_MAGIC.len() + 2 + name.len() + 4);
    header.extend_from_slice(TLV_MAGIC);
    header.extend_from_slice(&namelen.to_be_bytes());
    header.extend_from_slice(name);
    header.extend_from_slice(&size.to_be_bytes());
    Ok(header)
}

pub async fn write_header(
    output: &mut (impl AsyncWrite + std::marker::Unpin),
    name: &str,
    size: u32,
) -> Result<(), tokio::io::Error> {
    let header = encode_tlv_header(name, size)?;
    output.write_all(&header).await?;
    Ok(())
}

pub fn index_to_bin(index: &[(String, u32, u32)]) -> Result<Vec<u8>, EmbeddedNameError> {
    let mut data = vec![];
    // u8: name_len var: name u32: size u32: offset
    for (name, size, offset) in index.iter() {
        check_index_name(name)?;
        let name = name.as_bytes();
        data.push(name.len() as u8);
        data.extend_from_slice(name);
        data.extend_from_slice(&size.to_be_bytes());
        data.extend_from_slice(&offset.to_be_bytes());
    }
    Ok(data)
}

pub fn gen_index_header(
    base_end: u32,
    config_end: u32,
    theme_end: u32,
    index_end: u32,
    manifest_end: u32,
) -> Vec<u8> {
    let mut data = LAYOUT_MARKER.to_vec();
    data.extend_from_slice(&base_end.to_be_bytes());
    data.extend_from_slice(&config_end.to_be_bytes());
    data.extend_from_slice(&theme_end.to_be_bytes());
    data.extend_from_slice(&index_end.to_be_bytes());
    data.extend_from_slice(&manifest_end.to_be_bytes());
    data
}

pub async fn write_file(
    output: &mut (impl AsyncWrite + std::marker::Unpin),
    file: &mut PackFile,
) -> Result<(), tokio::io::Error> {
    // the TLV length field is 4 bytes
    let size = u32::try_from(file.size).map_err(|_| {
        tokio::io::Error::other(format!(
            "{} is {} bytes, over the 4 GiB an entry can hold",
            file.name, file.size
        ))
    })?;
    write_header(output, &file.name, size).await?;
    tokio::io::copy(&mut file.data, output).await?;
    Ok(())
}

/// 嵌入安装包的元数据：去掉 packing_info 后按键排序再序列化。
fn embed_metadata_bytes(mut metadata: RepoMetadata) -> Vec<u8> {
    metadata.packing_info.clear();
    let mut metadata = serde_json::json!(metadata);
    metadata.sort_all_objects();
    serde_json::to_string(&metadata).unwrap().into_bytes()
}

/// 分桶落盘顺序：[1,2,3,0,4]，即
/// 未变小文件 → 变化小文件 → 小补丁 → 大文件 → 大补丁。
const BUCKET_ORDER: [usize; 5] = [1, 2, 3, 0, 4];

fn get_file_pack_priority(
    file_name: &str,
    packing_info: Option<&Vec<Vec<String>>>,
) -> (u8, String) {
    if let Some(info) = packing_info {
        // 检查每个分类
        for (bucket, category) in info.iter().enumerate() {
            if category.contains(&file_name.to_string()) {
                let rank = BUCKET_ORDER
                    .iter()
                    .position(|b| *b == bucket)
                    .unwrap_or(BUCKET_ORDER.len()) as u8;
                return (rank, file_name.to_string());
            }
        }
    }

    // 未分类的文件放在最后，使用原有的字母排序
    (BUCKET_ORDER.len() as u8, file_name.to_string())
}

/// 由落盘顺序算出 `data_split_hint`：小文件与小补丁桶（1、2、3）在包内物理
/// 连续，允许跨块合并；大文件与大补丁各自独立，不能跨块。每个窗口从段首块
/// 的 TLV 头起点量到段末块 payload 末尾，坐标以 data_end（\0META 结束位置、
/// 即数据区起点）为 0，单段不超 `max_window`。
fn split_hint(
    files: &[PackFile],
    packing_info: &Vec<Vec<String>>,
    max_window: u64,
) -> Vec<(u64, u64)> {
    let mut windows = Vec::new();
    // 相对 data_end 的偏移：数据区第一块的 TLV 头起点为 0
    let mut pos = 0u64;
    let mut open: Option<u64> = None;
    let mut seg_len = 0u64;
    for file in files {
        let span = get_header_size(&file.name) as u64 + file.size as u64;
        let bucket = packing_info
            .iter()
            .position(|category| category.contains(&file.name));
        let mergeable = matches!(bucket, Some(1) | Some(2) | Some(3));
        if !mergeable {
            if let Some(start) = open.take() {
                windows.push((start, pos));
            }
            seg_len = 0;
        } else {
            if open.is_none() || seg_len + span > max_window {
                if let Some(start) = open.take() {
                    windows.push((start, pos));
                }
                open = Some(pos);
                seg_len = 0;
            }
            seg_len += span;
        }
        pos += span;
    }
    if let Some(start) = open.take() {
        windows.push((start, pos));
    }
    windows
}

#[cfg(test)]
pub(crate) mod test_pe {
    const PE_AT: usize = 0x100;
    const OPT_AT: usize = PE_AT + 24;
    const DIRS_REL: usize = 112;
    const OPT_SIZE: usize = DIRS_REL + 16 * 8;
    const CERT_DIR_AT: usize = OPT_AT + DIRS_REL + 4 * 8;

    /// 构造带 1 个节（`sections_end = 0x400`）的最小合法 PE32+ base，供签名态测试共用。
    pub(crate) fn mock_pe32plus_base() -> Vec<u8> {
        let mut base = vec![0u8; 0x400];
        base[0..2].copy_from_slice(b"MZ");
        base[0x3C..0x40].copy_from_slice(&(PE_AT as u32).to_le_bytes());
        base[PE_AT..PE_AT + 4].copy_from_slice(b"PE\0\0");
        base[PE_AT + 6..PE_AT + 8].copy_from_slice(&1u16.to_le_bytes());
        base[PE_AT + 20..PE_AT + 22].copy_from_slice(&(OPT_SIZE as u16).to_le_bytes());
        base[OPT_AT..OPT_AT + 2].copy_from_slice(&0x20bu16.to_le_bytes());
        base[OPT_AT + DIRS_REL - 4..OPT_AT + DIRS_REL].copy_from_slice(&16u32.to_le_bytes());
        let sec = OPT_AT + OPT_SIZE;
        base[sec + 16..sec + 20].copy_from_slice(&0x100u32.to_le_bytes());
        base[sec + 20..sec + 24].copy_from_slice(&0x300u32.to_le_bytes());
        base
    }

    /// 模拟打包后 Authenticode 签名：写入非零 `CheckSum` 与 `SECURITY_DIR`，
    /// 并在文件尾追加 8 字节对齐补零与 `cert_len` 字节的签名表，返回补零字节数。
    pub(crate) fn mock_sign_pe(bytes: &mut Vec<u8>, checksum: u32, cert_len: usize) -> usize {
        let pad = (8 - bytes.len() % 8) % 8;
        bytes.extend(std::iter::repeat_n(0u8, pad));
        let cert_at = bytes.len();
        bytes.extend(std::iter::repeat_n(0x30u8, cert_len));
        bytes[OPT_AT + 64..OPT_AT + 68].copy_from_slice(&checksum.to_le_bytes());
        bytes[CERT_DIR_AT..CERT_DIR_AT + 4].copy_from_slice(&(cert_at as u32).to_le_bytes());
        bytes[CERT_DIR_AT + 4..CERT_DIR_AT + 8].copy_from_slice(&(cert_len as u32).to_le_bytes());
        pad
    }
}

#[cfg(test)]
mod tests {
    use super::{get_file_pack_priority, index_to_bin, split_hint, write_header, PackFile};
    use crate::pack_format::{embedded_name::INDEX_NAME_MAX, get_header_size, scan_embedded};
    use tokio::io::AsyncWriteExt;

    const TEST_SEGMENT_MAX: u64 = 480 * 1024 * 1024;

    fn file(name: &str, size: usize) -> PackFile {
        PackFile {
            name: name.to_string(),
            size,
            data: Box::new(tokio::io::empty()),
        }
    }

    fn packing() -> Vec<Vec<String>> {
        vec![
            vec!["big.bin".to_string()],
            vec!["a.txt".to_string()],
            vec!["b.txt".to_string()],
            vec!["patch.kpatch".to_string()],
            vec!["bigpatch.kpatch".to_string()],
        ]
    }

    #[test]
    fn pack_order_is_small_then_large() {
        let packing = packing();
        let names = |n: &str| get_file_pack_priority(n, Some(&packing)).0;
        // 桶序 [1,2,3,0,4]：小文件/小补丁在前，大文件与大补丁在后。
        assert!(names("a.txt") < names("b.txt"));
        assert!(names("b.txt") < names("patch.kpatch"));
        assert!(names("patch.kpatch") < names("big.bin"));
        assert!(names("big.bin") < names("bigpatch.kpatch"));
        assert_eq!(names("bigpatch.kpatch"), 4);
    }

    #[test]
    fn split_hint_covers_only_mergeable_runs() {
        // 落盘序：a.txt(未变小) b.txt(变化小) patch(小补丁) big.bin(大) bigpatch(大补丁)
        let files = vec![
            file("a.txt", 10),
            file("b.txt", 20),
            file("patch.kpatch", 30),
            file("big.bin", 40),
            file("bigpatch.kpatch", 50),
        ];
        let windows = split_hint(&files, &packing(), TEST_SEGMENT_MAX);
        let small_span: u64 = ["a.txt", "b.txt", "patch.kpatch"]
            .iter()
            .map(|n| {
                get_header_size(n) as u64 + files.iter().find(|f| &f.name == n).unwrap().size as u64
            })
            .sum();
        assert_eq!(windows, vec![(0, small_span)]);
    }

    #[test]
    fn split_hint_cuts_runs_at_the_segment_cap() {
        let packing = vec![
            vec![],
            vec!["a.txt".to_string()],
            vec!["b.txt".to_string()],
            vec![],
            vec![],
        ];
        let each = (TEST_SEGMENT_MAX / 2) as usize;
        let files = vec![file("a.txt", each), file("b.txt", each)];
        let windows = split_hint(&files, &packing, TEST_SEGMENT_MAX);
        // 每段封顶 480 MiB：两个半段相邻但边界仍是切割点。
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].1, windows[1].0);
        assert!(windows[0].1 - windows[0].0 <= TEST_SEGMENT_MAX);
        assert!(windows[1].1 - windows[1].0 <= TEST_SEGMENT_MAX);
    }

    #[test]
    fn index_rejects_names_over_255_bytes() {
        let ok = vec![("n".repeat(INDEX_NAME_MAX), 1u32, 0u32)];
        assert!(index_to_bin(&ok).is_ok());
        let over = vec![("n".repeat(INDEX_NAME_MAX + 1), 1u32, 0u32)];
        assert!(index_to_bin(&over).is_err());
    }

    #[tokio::test]
    async fn tlv_name_over_512_bytes_round_trips() {
        let name = "n".repeat(600);
        let mut bytes = b"stub".to_vec();
        write_header(&mut bytes, &name, 3).await.unwrap();
        bytes.write_all(b"abc").await.unwrap();

        let entries = scan_embedded(&bytes);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, name);
        assert_eq!(entries[0].size, 3);
        assert_eq!(&bytes[entries[0].offset..], b"abc");
    }

    /// An entry whose length does not fit the 4-byte field fails before a
    /// byte is written, instead of a header with the length cut off.
    #[tokio::test]
    async fn entry_over_4_gib_is_refused() {
        let mut bytes = Vec::new();
        let err = super::write_file(
            &mut bytes,
            &mut super::PackFile {
                name: "big.bin".into(),
                size: u32::MAX as usize + 1,
                data: Box::new(tokio::io::empty()),
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("4 GiB"), "{err}");
        assert!(bytes.is_empty());
    }

    #[tokio::test]
    async fn theme_compression_packs_text_and_skips_binary_or_zstd() {
        let css = ".card { background: #1e1e1e; color: #f0f0f0; }\n"
            .repeat(8)
            .into_bytes();
        let packed_css = super::prepare_theme_bytes(css.clone()).await.unwrap();
        assert!(packed_css.starts_with(&super::ZSTD_MAGIC));
        assert!(packed_css.len() < css.len());
        let mut decoder =
            async_compression::tokio::bufread::ZstdDecoder::new(packed_css.as_slice());
        let mut decoded = Vec::new();
        tokio::io::copy(&mut decoder, &mut decoded).await.unwrap();
        assert_eq!(decoded, css);

        // Already-compressed zstd input (e.g. from `extract`) must not be wrapped again.
        let repacked = super::prepare_theme_bytes(packed_css.clone())
            .await
            .unwrap();
        assert_eq!(repacked, packed_css);

        // Incompressible tiny text stays raw.
        let tiny_css = b"a{color:red}".to_vec();
        assert_eq!(
            super::prepare_theme_bytes(tiny_css.clone()).await.unwrap(),
            tiny_css
        );

        // Known image headers are never compressed even when their tail is repetitive.
        let mut webp = b"RIFF0000WEBP".to_vec();
        webp.extend(std::iter::repeat_n(b'A', 256));
        assert_eq!(
            super::prepare_theme_bytes(webp.clone()).await.unwrap(),
            webp
        );

        let mut png = super::PNG_MAGIC.to_vec();
        png.extend(std::iter::repeat_n(b'A', 256));
        assert_eq!(super::prepare_theme_bytes(png.clone()).await.unwrap(), png);
    }

    #[test]
    fn verify_installer_head_covers_clear_layout_slices_and_field_matrix() {
        use crate::pack_format::{clear_layout, CLEAR_LAYOUT_HEAD_LEN};
        use crate::utils::metadata::InstallerInfo;
        use twox_hash::XxHash3_128;

        let mut head = vec![0x5Au8; CLEAR_LAYOUT_HEAD_LEN + 512];
        let layout = super::gen_index_header(0x1122_3344, 128, 64, 32, 16);
        head[64..64 + layout.len()].copy_from_slice(&layout);

        let mut expected_bytes = head.clone();
        assert!(clear_layout(&mut expected_bytes[..CLEAR_LAYOUT_HEAD_LEN]));
        let mut xxh_hasher = XxHash3_128::new();
        xxh_hasher.write(&expected_bytes);
        let xxh = format!("{:x}", xxh_hasher.finish_128());
        let md5 = chksum_md5::hash(&expected_bytes).to_hex_lowercase();

        let full = InstallerInfo {
            size: head.len() as u64,
            md5: Some(md5.clone()),
            xxh: Some(xxh.clone()),
        };
        // 单切片与多切片（含跨越清零窗口边界与空切片）结果完全一致
        super::verify_installer_head(&[&head], &full).unwrap();
        super::verify_installer_head(
            &[
                &head[..70],
                &[],
                &head[70..CLEAR_LAYOUT_HEAD_LEN + 64],
                &head[CLEAR_LAYOUT_HEAD_LEN + 64..],
            ],
            &full,
        )
        .unwrap();
        super::verify_installer_head(
            &[
                &head[..CLEAR_LAYOUT_HEAD_LEN],
                &head[CLEAR_LAYOUT_HEAD_LEN..],
            ],
            &full,
        )
        .unwrap();

        // 仅 xxh / 仅 md5 / 仅 size 无摘要
        let xxh_only = InstallerInfo {
            size: head.len() as u64,
            md5: None,
            xxh: Some(xxh.clone()),
        };
        super::verify_installer_head(&[&head[..200], &head[200..]], &xxh_only).unwrap();

        let md5_only = InstallerInfo {
            size: head.len() as u64,
            md5: Some(md5.clone()),
            xxh: None,
        };
        super::verify_installer_head(&[&head], &md5_only).unwrap();

        let size_only = InstallerInfo {
            size: head.len() as u64,
            md5: None,
            xxh: None,
        };
        super::verify_installer_head(&[&head[..300], &head[300..]], &size_only).unwrap();

        // 短于 512 字节的多切片头区同样正确抹零布局头
        let mut short = vec![0x33u8; 160];
        short[32..32 + layout.len()].copy_from_slice(&layout);
        let mut short_cleared = short.clone();
        assert!(clear_layout(&mut short_cleared));
        let mut short_hasher = XxHash3_128::new();
        short_hasher.write(&short_cleared);
        let short_info = InstallerInfo {
            size: short.len() as u64,
            md5: Some(chksum_md5::hash(&short_cleared).to_hex_lowercase()),
            xxh: Some(format!("{:x}", short_hasher.finish_128())),
        };
        super::verify_installer_head(&[&short[..40], &short[40..]], &short_info).unwrap();

        // size / xxh / md5 三类错配均精准报错
        let bad_size = InstallerInfo {
            size: head.len() as u64 + 1,
            md5: Some(md5.clone()),
            xxh: Some(xxh.clone()),
        };
        let err = super::verify_installer_head(&[&head], &bad_size).unwrap_err();
        let expected_bad = (head.len() + 1).to_string();
        let actual_len = head.len().to_string();
        assert!(
            err.contains("size mismatch")
                && err.contains(&expected_bad)
                && err.contains(&actual_len),
            "{err}"
        );

        let bad_xxh = InstallerInfo {
            size: head.len() as u64,
            md5: Some(md5.clone()),
            xxh: Some("deadbeef".into()),
        };
        let err = super::verify_installer_head(&[&head], &bad_xxh).unwrap_err();
        assert!(
            err.contains("xxh mismatch") && err.contains("deadbeef") && err.contains(&xxh),
            "{err}"
        );

        let bad_md5 = InstallerInfo {
            size: head.len() as u64,
            md5: Some("00000000000000000000000000000000".into()),
            xxh: Some(xxh),
        };
        let err = super::verify_installer_head(&[&head], &bad_md5).unwrap_err();
        assert!(
            err.contains("md5 mismatch")
                && err.contains("00000000000000000000000000000000")
                && err.contains(&md5),
            "{err}"
        );
    }

    #[cfg(windows)]
    mod pack_cli_installer_check_tests {
        use std::path::{Path, PathBuf};

        use super::super::pack_cli;
        use crate::cli::PackArgs;
        use crate::utils::metadata::{FileMeta, InstallerInfo, RepoMetadata};

        fn sample_pe() -> PathBuf {
            let root = std::env::var_os("SystemRoot")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
            root.join("System32").join("cmd.exe")
        }

        fn hash_bytes(bytes: &[u8]) -> (String, String) {
            let mut xxh = twox_hash::XxHash3_128::new();
            xxh.write(bytes);
            let md5 = chksum_md5::hash(bytes).to_hex_lowercase();
            (format!("{:x}", xxh.finish_128()), md5)
        }

        fn pack_args(
            base: &Path,
            config: &Path,
            output: &Path,
            metadata: Option<PathBuf>,
            data_dir: Option<PathBuf>,
            image: Option<PathBuf>,
        ) -> PackArgs {
            PackArgs {
                output: output.to_path_buf(),
                config: config.to_path_buf(),
                image,
                metadata,
                data_dir,
                icon: None,
                base: Some(base.to_path_buf()),
                max_window_mib: 480,
            }
        }

        fn write_metadata(path: &Path, installer: Option<InstallerInfo>) {
            let meta = RepoMetadata {
                repo_name: "Demo".into(),
                tag_name: "v1".into(),
                hashed: vec![FileMeta {
                    file_name: "a.txt".into(),
                    size: 5,
                    md5: None,
                    xxh: Some("filehash".into()),
                    installer: None,
                }],
                patches: vec![],
                installer,
                deletes: vec![],
                packing_info: vec![],
                data_split_hint: None,
            };
            std::fs::write(path, serde_json::to_vec(&meta).unwrap()).unwrap();
        }

        #[tokio::test]
        async fn pack_cli_enforces_installer_head_and_preserves_exempt_paths() {
            let dir =
                std::env::temp_dir().join(format!("kachina-pack-check-{}", uuid::Uuid::new_v4()));
            let data_dir = dir.join("data");
            std::fs::create_dir_all(&data_dir).unwrap();
            let pe = sample_pe();
            let config = dir.join("config.json");
            std::fs::write(
                &config,
                r#"{"windowTitle":"Demo Title","appName":"DemoApp"}"#,
            )
            .unwrap();
            let image = dir.join("theme.css");
            std::fs::write(
                &image,
                ".card { background: #1e1e1e; color: #f0f0f0; }\n".repeat(8),
            )
            .unwrap();
            std::fs::write(data_dir.join("filehash"), b"hello").unwrap();

            // 构造一次基准在线包（无图与带图各一份）
            let updater = dir.join("updater.exe");
            pack_cli(pack_args(&pe, &config, &updater, None, None, None))
                .await
                .unwrap();
            let updater_bytes = std::fs::read(&updater).unwrap();
            let (xxh, md5) = hash_bytes(&updater_bytes);

            let updater_img = dir.join("updater-img.exe");
            pack_cli(pack_args(
                &pe,
                &config,
                &updater_img,
                None,
                None,
                Some(image.clone()),
            ))
            .await
            .unwrap();
            let updater_img_bytes = std::fs::read(&updater_img).unwrap();
            let (img_xxh, img_md5) = hash_bytes(&updater_img_bytes);

            // 无图离线包一致通过
            let meta_plain = dir.join("meta-plain.json");
            write_metadata(
                &meta_plain,
                Some(InstallerInfo {
                    size: updater_bytes.len() as u64,
                    md5: Some(md5),
                    xxh: Some(xxh.clone()),
                }),
            );
            let out_plain = dir.join("offline-plain.exe");
            pack_cli(pack_args(
                &pe,
                &config,
                &out_plain,
                Some(meta_plain.clone()),
                Some(data_dir.clone()),
                None,
            ))
            .await
            .unwrap();
            assert!(out_plain.exists());

            // 带 --image 离线包一致通过（走主题 zstd 压缩路径）
            let meta_img = dir.join("meta-img.json");
            write_metadata(
                &meta_img,
                Some(InstallerInfo {
                    size: updater_img_bytes.len() as u64,
                    md5: Some(img_md5),
                    xxh: Some(img_xxh),
                }),
            );
            let out_img = dir.join("offline-img.exe");
            pack_cli(pack_args(
                &pe,
                &config,
                &out_img,
                Some(meta_img),
                Some(data_dir.clone()),
                Some(image.clone()),
            ))
            .await
            .unwrap();
            assert!(out_img.exists());

            // 错配时拒绝（带图走完头区哈希比对），不覆写既有目标文件且不残留临时文件
            let meta_bad = dir.join("meta-bad.json");
            write_metadata(
                &meta_bad,
                Some(InstallerInfo {
                    size: updater_img_bytes.len() as u64,
                    md5: None,
                    xxh: Some("deadbeef".into()),
                }),
            );
            let protected = dir.join("existing.exe");
            std::fs::write(&protected, b"keep-existing-installer").unwrap();
            let err = pack_cli(pack_args(
                &pe,
                &config,
                &protected,
                Some(meta_bad),
                Some(data_dir.clone()),
                Some(image),
            ))
            .await
            .unwrap_err();
            assert!(
                err.contains("xxh mismatch") && err.contains("deadbeef"),
                "{err}"
            );
            assert_eq!(
                std::fs::read(&protected).unwrap(),
                b"keep-existing-installer"
            );
            let leftover_tmp = std::fs::read_dir(&dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .any(|e| e.file_name().to_string_lossy().contains(".kachina-tmp-"));
            assert!(!leftover_tmp, "failed pack left temporary output behind");

            // 豁免路径 1：metadata.installer = None 的离线包通过
            let meta_none = dir.join("meta-none.json");
            write_metadata(&meta_none, None);
            let out_none = dir.join("offline-no-installer.exe");
            pack_cli(pack_args(
                &pe,
                &config,
                &out_none,
                Some(meta_none),
                Some(data_dir),
                None,
            ))
            .await
            .unwrap();
            assert!(out_none.exists());

            // 豁免路径 2：空 files 的在线包即使携带不匹配的 metadata.installer 也通过
            let meta_online_bad = dir.join("meta-online-bad.json");
            write_metadata(
                &meta_online_bad,
                Some(InstallerInfo {
                    size: 123,
                    md5: None,
                    xxh: Some("deadbeef".into()),
                }),
            );
            let out_online = dir.join("online-with-meta.exe");
            pack_cli(pack_args(
                &pe,
                &config,
                &out_online,
                Some(meta_online_bad),
                None,
                None,
            ))
            .await
            .unwrap();
            assert!(out_online.exists());

            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
