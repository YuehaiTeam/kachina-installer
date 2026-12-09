use fmmap::tokio::{AsyncMmapFile, AsyncMmapFileExt};
use std::path::Path;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom};

use super::pack::gen_index_header;
use crate::pack_format::{
    parse_pack_layout, payload_end_offset, read_json, scan_embedded, strip_pe_signature,
    PackLayout, LAYOUT_SEARCH_LEN,
};
use crate::{cli::ReplaceBinArgs, local::get_reader_for_bundle};

const DOS_STUB: &[u8] = b"This program cannot be run in DOS mode";

impl PackLayout {
    pub fn to_header(&self) -> Vec<u8> {
        gen_index_header(
            self.base_end,
            self.config_len,
            self.theme_len,
            self.index_len,
            self.manifest_len,
        )
    }
}

async fn parse_installer_index(input: &Path) -> Result<PackLayout, String> {
    let file = AsyncMmapFile::open(input)
        .await
        .map_err(|e| e.to_string())?;
    let search_len = file.len().min(LAYOUT_SEARCH_LEN);
    parse_pack_layout(file.slice(0, search_len))
        .ok_or_else(|| "Failed to find a complete !KachinaInstaller! header in file".to_string())
}

async fn payload_start(input: &Path) -> Result<u64, String> {
    let file = AsyncMmapFile::open(input)
        .await
        .map_err(|e| e.to_string())?;
    let first = scan_embedded(file.as_slice())
        .into_iter()
        .next()
        .ok_or_else(|| "Input has no packed !IN payload".to_string())?;
    Ok(first.raw_offset as u64)
}

/// 换上的 base 不带包内应用的名称与图标。按原包 `\0CONFIG` 的 `windowTitle`（FileDescription）、
/// `appName`（ProductName）写入版本字符串，有 `--icon` 时写入图标，规则与 pack 相同。
async fn apply_app_resources(
    input: &Path,
    base: Vec<u8>,
    icon: Option<&Path>,
) -> Result<Vec<u8>, String> {
    let file = AsyncMmapFile::open(input)
        .await
        .map_err(|e| e.to_string())?;
    let bytes = file.as_slice();
    let config: Option<serde_json::Value> = read_json(bytes, &scan_embedded(bytes), "\0CONFIG")
        .map_err(|e| format!("Malformed \\0CONFIG in input: {e}"))?;
    drop(file);
    let field = |key: &str| {
        config
            .as_ref()
            .and_then(|c| c.get(key))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    let strings = [
        ("FileDescription", field("windowTitle")),
        ("ProductName", field("appName")),
    ];
    if strings.iter().all(|(_, v)| v.is_none()) && icon.is_none() {
        return Ok(base);
    }

    let tmp = std::env::temp_dir().join(format!(
        "kachina_replace_bin_{}_{}.exe",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    tokio::fs::write(&tmp, &base)
        .await
        .map_err(|e| format!("Failed to write {}: {e}", tmp.display()))?;
    let updated = (|| {
        let pairs: Vec<(&str, &str)> = strings
            .iter()
            .filter_map(|(key, value)| value.as_ref().map(|value| (*key, value.as_str())))
            .collect();
        crate::pe_res::update_pe_resources(&tmp, &pairs, icon, true)
    })();
    let result = match updated {
        Ok(()) => tokio::fs::read(&tmp)
            .await
            .map_err(|e| format!("Failed to read {}: {e}", tmp.display())),
        Err(e) => Err(e),
    };
    let _ = tokio::fs::remove_file(&tmp).await;
    result
}

async fn copy_data_range(
    input: &Path,
    output: &mut File,
    start: u64,
    len: u64,
) -> Result<(), String> {
    let input_file = AsyncMmapFile::open(input)
        .await
        .map_err(|e| e.to_string())?;
    if start.saturating_add(len) > input_file.len() as u64 {
        return Err(format!(
            "Copy range {start}+{len} exceeds input size {}",
            input_file.len()
        ));
    }
    let chunk_size = 8192u64;
    let mut copied = 0u64;
    while copied < len {
        let to_copy = (len - copied).min(chunk_size);
        let data = input_file.slice((start + copied) as usize, to_copy as usize);
        output.write_all(data).await.map_err(|e| e.to_string())?;
        copied += to_copy;
    }
    Ok(())
}

fn find_dos_stub(buffer: &[u8]) -> Result<usize, String> {
    buffer
        .windows(DOS_STUB.len())
        .position(|window| window == DOS_STUB)
        .ok_or_else(|| "Failed to find DOS mode string in PE header".to_string())
}

async fn update_pe_header(output: &mut File, new_index_header: &[u8]) -> Result<(), String> {
    output
        .seek(SeekFrom::Start(0))
        .await
        .map_err(|e| e.to_string())?;
    let mut buffer = vec![0u8; 8192];
    let bytes_read = output.read(&mut buffer).await.map_err(|e| e.to_string())?;
    buffer.truncate(bytes_read);
    let pos = find_dos_stub(&buffer)?;
    if new_index_header.len() != DOS_STUB.len() {
        return Err(format!(
            "Index header length ({}) doesn't match DOS stub length ({})",
            new_index_header.len(),
            DOS_STUB.len()
        ));
    }
    output
        .seek(SeekFrom::Start(pos as u64))
        .await
        .map_err(|e| e.to_string())?;
    output
        .write_all(new_index_header)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// 输入与输出可能经相对路径、符号链接或硬链接指向同一文件（仅比较字符串
/// 路径覆盖不了），先创建输出会截断输入。因此一律写同目录临时文件，全部
/// 成功后再替换正式输出；失败时清理临时文件，输入不受影响。
fn temp_sibling(output: &Path) -> Result<std::path::PathBuf, String> {
    let file_name = output
        .file_name()
        .ok_or_else(|| format!("Invalid output path: {}", output.display()))?;
    let parent = output.parent().unwrap_or_else(|| Path::new("."));
    Ok(parent.join(format!(
        ".{}.tmp{}",
        file_name.to_string_lossy(),
        std::process::id()
    )))
}

pub async fn replace_base(
    input: &Path,
    output: &Path,
    new_base: &[u8],
) -> Result<PackLayout, String> {
    if new_base.len() > u32::MAX as usize {
        return Err("New base is larger than 4GiB".to_string());
    }
    let old_layout = parse_installer_index(input).await?;
    let start = payload_start(input).await?;
    let input_file = AsyncMmapFile::open(input)
        .await
        .map_err(|e| e.to_string())?;
    // 若输入包带打包后追加的 Authenticode 签名表，换头时不把旧签名表拷进新包。
    let payload_end = payload_end_offset(input_file.as_slice()) as u64;
    drop(input_file);
    if start > payload_end {
        return Err("Packed payload start exceeds input size".to_string());
    }

    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("Failed to create output directory: {e}"))?;
        }
    }

    let mut clean_base = new_base.to_vec();
    strip_pe_signature(&mut clean_base);

    let temp_output = temp_sibling(output)?;
    let write_result = async {
        let mut output_file = File::create(&temp_output)
            .await
            .map_err(|e| e.to_string())?;
        output_file
            .write_all(&clean_base)
            .await
            .map_err(|e| e.to_string())?;
        copy_data_range(input, &mut output_file, start, payload_end - start).await?;
        output_file.flush().await.map_err(|e| e.to_string())?;
        drop(output_file);

        let new_layout = PackLayout {
            base_end: clean_base.len() as u32,
            config_len: old_layout.config_len,
            theme_len: old_layout.theme_len,
            index_len: old_layout.index_len,
            manifest_len: old_layout.manifest_len,
        };

        let mut output_file = File::options()
            .read(true)
            .write(true)
            .open(&temp_output)
            .await
            .map_err(|e| e.to_string())?;
        update_pe_header(&mut output_file, &new_layout.to_header()).await?;
        output_file.flush().await.map_err(|e| e.to_string())?;
        Ok(new_layout)
    }
    .await;

    match write_result {
        Ok(new_layout) => {
            tokio::fs::rename(&temp_output, output).await.map_err(|e| {
                let _ = std::fs::remove_file(&temp_output);
                format!("Failed to replace output {}: {e}", output.display())
            })?;
            Ok(new_layout)
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&temp_output).await;
            Err(e)
        }
    }
}

pub async fn replace_bin_cli(args: ReplaceBinArgs) -> Result<(), String> {
    if !args.input.exists() {
        return Err(format!(
            "Input file does not exist: {}",
            args.input.display()
        ));
    }

    println!("Parsing installer index...");
    let old_index = parse_installer_index(&args.input).await?;
    println!("Original layout: {:?}", old_index);

    println!("Loading new base binary...");
    let new_base_data = if let Some(base) = &args.base {
        tokio::fs::read(base)
            .await
            .map_err(|e| format!("Failed to read base binary {}: {e}", base.display()))?
    } else {
        let mut data = Vec::new();
        let mut reader = get_reader_for_bundle().await.map_err(|e| e.to_string())?;
        tokio::io::copy(&mut reader, &mut data)
            .await
            .map_err(|e| e.to_string())?;
        data
    };
    if let Some(icon) = &args.icon {
        if !icon.exists() {
            return Err(format!("Icon file not found: {}", icon.display()));
        }
    }
    println!("Updating resources of new base...");
    let new_base_data =
        apply_app_resources(&args.input, new_base_data, args.icon.as_deref()).await?;

    println!("New base size: {} bytes", new_base_data.len());
    println!("Old base size: {} bytes", old_index.base_end);

    println!("Writing new installer...");
    let new_layout = replace_base(&args.input, &args.output, &new_base_data).await?;
    println!("New layout: {:?}", new_layout);
    println!(
        "Successfully created new installer: {}",
        args.output.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack_format::TLV_MAGIC;

    fn pe_with(marker: &[u8], pad: usize) -> Vec<u8> {
        let mut data = b"MZ\x90\x00".to_vec();
        data.extend_from_slice(&[0u8; 32]);
        data.extend_from_slice(marker);
        data.extend(std::iter::repeat_n(0u8, pad));
        data
    }

    fn config_tlv(body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(TLV_MAGIC);
        let name = b"\0CONFIG";
        out.extend_from_slice(&(name.len() as u16).to_be_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn pack_layout_roundtrip() {
        let layout = PackLayout {
            base_end: 1000,
            config_len: 40,
            theme_len: 0,
            index_len: 80,
            manifest_len: 120,
        };
        let parsed = parse_pack_layout(&layout.to_header()).unwrap();
        assert_eq!(parsed, layout);
        assert_eq!(layout.to_header().len(), DOS_STUB.len());
    }

    #[test]
    fn header_stores_lengths_not_end_offsets() {
        let header = gen_index_header(8000, 40, 0, 80, 120);
        let layout = parse_pack_layout(&header).unwrap();
        assert_eq!(layout.base_end, 8000);
        assert_eq!(layout.config_len, 40);
        assert_ne!(layout.config_len, 8000 + 40);
    }

    #[tokio::test]
    async fn replace_keeps_payload_and_section_lengths() {
        let config = config_tlv(br#"{"appName":"Demo"}"#);
        let mut old_base = pe_with(DOS_STUB, 16);
        let old_layout = PackLayout {
            base_end: old_base.len() as u32,
            config_len: config.len() as u32,
            theme_len: 0,
            index_len: 0,
            manifest_len: 0,
        };
        let header = old_layout.to_header();
        let pos = find_dos_stub(&old_base).unwrap();
        old_base[pos..pos + header.len()].copy_from_slice(&header);

        let mut input = old_base;
        input.extend_from_slice(&config);

        let new_base = pe_with(DOS_STUB, 64);
        assert_ne!(new_base.len(), old_layout.base_end as usize);

        let dir = std::env::temp_dir().join(format!(
            "kachina-replace-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let input_path = dir.join("old.exe");
        let output_path = dir.join("new.exe");
        tokio::fs::write(&input_path, &input).await.unwrap();

        let new_layout = replace_base(&input_path, &output_path, &new_base)
            .await
            .unwrap();
        assert_eq!(new_layout.base_end, new_base.len() as u32);
        assert_eq!(new_layout.config_len, config.len() as u32);
        assert_eq!(new_layout.index_len, 0);

        let output = tokio::fs::read(&output_path).await.unwrap();
        assert_eq!(&output[new_base.len()..], config.as_slice());
        assert_eq!(&output[new_base.len()..new_base.len() + 4], TLV_MAGIC);
        let parsed = parse_pack_layout(&output[..8192.min(output.len())]).unwrap();
        assert_eq!(parsed, new_layout);
        assert!(find_dos_stub(&output).is_err());

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn replace_in_place_does_not_destroy_input() {
        let config = config_tlv(br#"{"appName":"Demo"}"#);
        let mut old_base = pe_with(DOS_STUB, 16);
        let old_layout = PackLayout {
            base_end: old_base.len() as u32,
            config_len: config.len() as u32,
            theme_len: 0,
            index_len: 0,
            manifest_len: 0,
        };
        let header = old_layout.to_header();
        let pos = find_dos_stub(&old_base).unwrap();
        old_base[pos..pos + header.len()].copy_from_slice(&header);

        let mut input = old_base;
        input.extend_from_slice(&config);

        let new_base = pe_with(DOS_STUB, 64);

        let dir = std::env::temp_dir().join(format!(
            "kachina-replace-inplace-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let input_path = dir.join("old.exe");
        tokio::fs::write(&input_path, &input).await.unwrap();

        // 输入与输出是同一个文件：不得先截断再复制，结果必须等价于正常替换
        let new_layout = replace_base(&input_path, &input_path, &new_base)
            .await
            .unwrap();
        assert_eq!(new_layout.base_end, new_base.len() as u32);

        let output = tokio::fs::read(&input_path).await.unwrap();
        assert_eq!(&output[new_base.len()..], config.as_slice());
        // DOS stub 位置已被覆写为索引头，说明临时文件完成后才替换正式输出
        let parsed = parse_pack_layout(&output[..8192.min(output.len())]).unwrap();
        assert_eq!(parsed, new_layout);
        assert!(find_dos_stub(&output).is_err());

        // 成功后不残留临时文件
        let mut entries = tokio::fs::read_dir(&dir).await.unwrap();
        let mut names = Vec::new();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        assert_eq!(names, vec!["old.exe".to_string()]);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn replace_base_strips_trailing_authenticode_signature_from_signed_input() {
        let mut old_base = crate::pack::test_pe::mock_pe32plus_base();
        let base_end = old_base.len();
        let config = config_tlv(br#"{"appName":"Demo"}"#);
        let old_layout = PackLayout {
            base_end: base_end as u32,
            config_len: config.len() as u32,
            theme_len: 0,
            index_len: 0,
            manifest_len: 0,
        };
        let header = old_layout.to_header();
        old_base[0x4E..0x4E + header.len()].copy_from_slice(&header);

        let mut input = old_base;
        input.extend_from_slice(&config);
        let pad = crate::pack::test_pe::mock_sign_pe(&mut input, 0x1357_2468, 48);

        let new_base = pe_with(DOS_STUB, 64);
        let dir =
            std::env::temp_dir().join(format!("kachina-replace-sign-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let input_path = dir.join("signed.exe");
        let output_path = dir.join("out.exe");
        tokio::fs::write(&input_path, &input).await.unwrap();

        replace_base(&input_path, &output_path, &new_base)
            .await
            .unwrap();
        let output = tokio::fs::read(&output_path).await.unwrap();
        // 不应把旧的 48 字节签名表拷进换头后的包
        assert_eq!(output.len(), new_base.len() + config.len() + pad);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
