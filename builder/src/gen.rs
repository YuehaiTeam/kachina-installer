use std::{
    collections::HashSet,
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

use async_compression::tokio::bufread::ZstdEncoder;
use hdiff_sys::safe_create_single_patch;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use tokio::{io::AsyncWriteExt, task::JoinSet};

use crate::{
    cli::GenArgs,
    metadata::deep_generate_metadata,
    old_version::{canonicalize_updater_bytes, xxh_of, OldVersion},
    utils::{
        metadata::{FileMeta, InstallerInfo, PatchInfo, PatchSide, RepoMetadata},
        progressed_read::ReadWithCallback,
    },
};

/// 读入 `-u` 指定的更新器，返回 `(规范化无签名镜像, 磁盘原始字节 xxh)`：
/// 后者用于当已签名更新器位于 `input_dir` 内时同样能将它从 `metadata.hashed` 剔除。
async fn read_canonical_updater(path: &Path) -> Result<(Vec<u8>, String), String> {
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|e| format!("failed to read updater {}: {e}", path.display()))?;
    let raw_xxh = xxh_of(&bytes);
    Ok((canonicalize_updater_bytes(bytes), raw_xxh))
}

fn filter_updater_from_metadata(
    metadata: &mut Vec<FileMeta>,
    installer_xxh: &str,
    raw_updater_xxh: &str,
) {
    metadata.retain(|x| {
        let hash = x.xxh.as_deref();
        hash != Some(installer_xxh) && hash != Some(raw_updater_xxh)
    });
}

/// diff/压缩的任务模型：`meta.file_name` 是安装后的逻辑路径，`source_path`
/// 才是本次生成的物理输入——`-u` 指定的 updater（可用 `-p` 改名安装）与
/// input_dir 下的同名文件不是同一个文件，补丁必须从 source_path 读新数据。
#[derive(Clone)]
struct GenTask {
    meta: FileMeta,
    source_path: std::path::PathBuf,
    /// 由 `-u` 构建的 updater 任务：安装包旧版本里它不在 metadata.hashed，
    /// 而是经 `normalize_installer_head` 规范化后的包头部，按任务标记而非按文件名识别。
    is_updater: bool,
}

pub async fn gen_cli(args: GenArgs) {
    let pb_style = ProgressStyle::with_template("[{elapsed_precise}] {bar:20.cyan/blue} {msg} ")
        .unwrap()
        .progress_chars("##-");
    let pb_style_total =
        ProgressStyle::with_template("[{elapsed_precise}] {bar:20.cyan/blue} {pos}/{len} {msg} ")
            .unwrap()
            .progress_chars("##-");
    // ensure output_dir
    println!("Creating output directory...");
    let _ = tokio::fs::create_dir_all(&args.output_dir).await;
    // hash updater (canonicalized unsigned image so signed/unsigned inputs agree)
    let mut installer = None;
    let mut canonical_updater: Option<Arc<Vec<u8>>> = None;
    let mut raw_updater_xxh: Option<String> = None;
    if let Some(updater) = args.updater.as_ref() {
        println!("Hashing updater...");
        let (canonical, raw_xxh) = read_canonical_updater(updater)
            .await
            .expect("failed to read updater");
        let hash = xxh_of(&canonical);
        let size = canonical.len() as u64;
        canonical_updater = Some(Arc::new(canonical));
        raw_updater_xxh = Some(raw_xxh);
        installer = Some(InstallerInfo {
            size,
            md5: None,
            xxh: Some(hash),
        });
    }
    println!("Generating metadata...");
    let mut metadata = deep_generate_metadata(&args.input_dir)
        .await
        .expect("failed to generate metadata");
    if let (Some(installer), Some(raw_xxh)) = (installer.as_ref(), raw_updater_xxh.as_deref()) {
        // remove updater from metadata (matching either canonical or signed on-disk bytes)
        filter_updater_from_metadata(&mut metadata, installer.xxh.as_deref().unwrap(), raw_xxh);
    }
    let mut tasks: Vec<GenTask> = metadata
        .iter()
        .map(|file| GenTask {
            meta: file.clone(),
            source_path: args.input_dir.join(&file.file_name),
            is_updater: false,
        })
        .collect();
    if let (Some(updater), Some(installer)) = (args.updater.as_ref(), installer.as_ref()) {
        let file_name = if let Some(name) = args.updater_name.as_ref() {
            name.clone()
        } else if let Some(name) = updater.file_name() {
            name.to_string_lossy().to_string()
        } else {
            panic!("failed to get updater name");
        };
        tasks.push(GenTask {
            meta: FileMeta {
                file_name,
                size: installer.size,
                md5: installer.md5.clone(),
                xxh: installer.xxh.clone(),
                installer: None,
            },
            source_path: updater.clone(),
            is_updater: true,
        });
    }
    println!("Writting metadata to {:?}", args.output_metadata);
    let mut repometa = RepoMetadata {
        repo_name: args.repo,
        tag_name: args.tag,
        hashed: metadata.clone(),
        patches: Vec::new(),
        installer,
        deletes: Vec::new(),
        packing_info: Vec::new(),
        data_split_hint: None,
    };
    let metadata_str = serde_json::to_string(&repometa).expect("failed to serialize metadata");
    tokio::fs::write(&args.output_metadata, metadata_str)
        .await
        .expect("failed to write metadata");
    // -d 的值是目录或安装包，可混合与重复；安装包同时提供可复用的压缩帧
    let mut old_versions: Vec<Arc<OldVersion>> = Vec::new();
    if let Some(diff_vers) = args.diff_vers.as_ref() {
        for spec in diff_vers {
            match OldVersion::open(spec).await {
                Ok(old) => old_versions.push(Arc::new(old)),
                Err(e) => {
                    eprintln!("Failed to open diff version {spec}: {e}");
                    std::process::exit(1);
                }
            }
        }
    }
    let reused_count = Arc::new(AtomicUsize::new(0));
    let compressed_count = Arc::new(AtomicUsize::new(0));
    println!("Compressing files...");
    let multi_pg = MultiProgress::new();

    // create a progress bar to track overall status
    let pb_main = multi_pg.add(ProgressBar::new(metadata.len() as u64));
    pb_main.set_style(pb_style_total.clone());
    pb_main.set_message("TOTAL");

    // Make the main progress bar render immediately rather than waiting for the
    // first task to finish.
    pb_main.tick();

    // tokio::task::JoinSet
    // setup the JoinSet to manage the join handles for our futures
    let mut set = JoinSet::new();

    let mut last_item = false;

    // iterate over our downloads vec and
    // spawn a background task for each download (do_stuff)
    // Does not spawn more tasks than MAX_CONCURRENT "allows"
    for (index, file) in metadata.iter().enumerate() {
        let pb_main_ = pb_main.clone();
        if index == metadata.len() - 1 {
            last_item = true;
        }

        // create a progress bar for each download and set the style
        // using insert_before() so that pb_main stays below the other progress bars
        let pb_task = multi_pg.insert_before(&pb_main, ProgressBar::new(file.size));
        pb_task.set_style(pb_style.clone());

        // spawns a background task immediatly no matter if the future is awaited
        // https://docs.rs/tokio/latest/tokio/task/struct.JoinSet.html#method.spawn
        let file = file.clone();
        let output = args.output_dir.clone();
        let input: std::path::PathBuf = args.input_dir.clone();
        let old_versions = old_versions.clone();
        let reused_count = reused_count.clone();
        let compressed_count = compressed_count.clone();
        set.spawn(tokio::task::spawn_blocking(move || {
            // create new tokio runtime for each task
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let display_name = file.file_name.clone().replace("\\", "/");
                // copy file to output_dir
                let file_path = input.join(&file.file_name);
                let hash = if let Some(hash) = file.xxh.as_ref() {
                    hash
                } else if let Some(hash) = file.md5.as_ref() {
                    hash
                } else {
                    panic!("file has no hash");
                };
                let output_path = output.join(hash);
                pb_task.set_message(format!("     {display_name:?}"));
                // 复用旧安装包里同名压缩帧：验证通过（恰好一个占满条目的帧、
                // 解码大小与 xxh 符合）时原样拷贝，跳过重新压缩
                if let Some(xxh) = file.xxh.as_ref() {
                    for old in old_versions.iter() {
                        if let Some(frame) = old.verified_frame(hash, file.size, xxh) {
                            tokio::fs::write(&output_path, frame)
                                .await
                                .expect("failed to write reused frame");
                            reused_count.fetch_add(1, Ordering::Relaxed);
                            if !console::Term::stdout().is_term() {
                                println!("Reused frame for {display_name:?}");
                            }
                            pb_task.finish_with_message(format!("DONE {display_name:?}"));
                            return;
                        }
                    }
                }
                let task_ = pb_task.clone();
                let pb_main_ = pb_main_.clone();
                let reader = tokio::fs::File::open(file_path).await.unwrap();
                let reader = ReadWithCallback {
                    reader,
                    callback: move |chunk| {
                        task_.inc(chunk as u64);
                        pb_main_.tick();
                    },
                };
                let reader = tokio::io::BufReader::new(reader);
                let mut encoder = ZstdEncoder::with_quality(reader, async_compression::Level::Best);
                let mut writer = tokio::fs::File::create(output_path).await.unwrap();
                tokio::io::copy(&mut encoder, &mut writer)
                    .await
                    .expect("failed to compress file");
                compressed_count.fetch_add(1, Ordering::Relaxed);
                if !console::Term::stdout().is_term() {
                    println!("Compressed {display_name:?}");
                }
                pb_task.finish_with_message(format!("DONE {display_name:?}"));
            });
        }));

        // when limit is reached, wait until a running task finishes
        // await the future (join_next().await) and get the execution result
        // here result would be a download id(u64), as you can see in signature of do_stuff
        while set.len() >= args.zstd_concurrency || last_item {
            match set.join_next().await {
                Some(res) => {
                    if let Err(e) = res {
                        eprintln!("Zstd Task Error: {e:?}");
                        std::process::exit(1);
                    }
                    let res = res.unwrap();
                    if let Err(e) = res {
                        eprintln!("Zstd Task Error: {e:?}");
                        std::process::exit(1);
                    }
                }
                None => {
                    break;
                }
            };
            pb_main.inc(1);
        }
    }
    pb_main.finish_with_message("Compression finished");
    println!(
        "Reused {} frames, compressed {} files",
        reused_count.load(Ordering::Relaxed),
        compressed_count.load(Ordering::Relaxed)
    );
    // compress and copy installer
    if let (Some(installer), Some(updater_bytes)) =
        (repometa.installer.as_ref(), canonical_updater.as_ref())
    {
        let output_path = args.output_dir.join(installer.xxh.as_ref().unwrap());
        println!("Compressing installer to {output_path:?}");
        let reader = tokio::io::BufReader::new(updater_bytes.as_slice());
        let mut encoder = ZstdEncoder::with_quality_and_params(
            reader,
            async_compression::Level::Best,
            &[async_compression::zstd::CParameter::nb_workers(
                num_cpus::get() as u32,
            )],
        );
        let mut writer = tokio::fs::File::create(output_path)
            .await
            .expect("failed to create file");
        tokio::io::copy(&mut encoder, &mut writer)
            .await
            .expect("failed to compress file");
    }
    // check diffs
    if !old_versions.is_empty() {
        let task_metas: Vec<FileMeta> = tasks.iter().map(|t| t.meta.clone()).collect();
        {
            let mut ignore = ignore::gitignore::GitignoreBuilder::new("/");
            if let Some(diff_ignore) = args.diff_ignore.as_ref() {
                for ignore_file in diff_ignore.iter() {
                    ignore.add_line(None, ignore_file).unwrap();
                }
            }
            let ignore = ignore.build().unwrap();
            let mut diffs = Vec::new();
            let mut deletes = Vec::new();
            let diff_specs: Vec<String> = args.diff_vers.clone().unwrap_or_default();
            // loop through diff_versions
            for (diff_index, diff_ver) in old_versions.iter().enumerate() {
                let diff_spec = diff_specs.get(diff_index).cloned().unwrap_or_default();
                // loop through current metadata
                let multi_pg = MultiProgress::new();

                // create a progress bar to track overall status
                let pb_main = multi_pg.add(ProgressBar::new(tasks.len() as u64));
                pb_main.set_style(pb_style_total.clone());
                pb_main.set_message(format!("DIFF TOTAL {diff_spec}"));

                // Make the main progress bar render immediately rather than waiting for the
                // first task to finish.
                pb_main.tick();

                // tokio::task::JoinSet
                // setup the JoinSet to manage the join handles for our futures
                let mut set = JoinSet::new();

                for (index, task) in tasks.iter().enumerate() {
                    let last_item = index + 1 == tasks.len();

                    let output_dir = args.output_dir.clone();
                    let diff_ver = diff_ver.clone();

                    // spawns a background task immediatly no matter if the future is awaited
                    // https://docs.rs/tokio/latest/tokio/task/struct.JoinSet.html#method.spawn
                    let task = task.clone();
                    let ignore = ignore.clone();
                    let canonical_updater = canonical_updater.clone();
                    set.spawn(async move {
                        let is_updater = task.is_updater;
                        let file = task.meta;
                        if ignore
                            .matched_path_or_any_parents(&file.file_name, false)
                            .is_ignore()
                        {
                            println!("File {:?} ignored", file.file_name);
                            return None;
                        }
                        // file should > 1M
                        if file.size < 1024 * 1024 {
                            println!("File {:?} too small, skipped", file.file_name);
                            return None;
                        }
                        // check if file exists in diff_ver
                        let Some(old) = diff_ver.old_info(&file.file_name, is_updater).await else {
                            // file not found in diff_ver, skip
                            println!("File {:?} not found in diff_ver, skipped", file.file_name);
                            return None;
                        };
                        let old_hash = old.hash;
                        if old_hash == *file.xxh.as_ref().unwrap() {
                            // hash same, skip
                            println!("File {:?} hash same, skipped", file.file_name);
                            return None;
                        }
                        // hash different, generate diff
                        let output_path = output_dir.join(format!(
                            "{}_{}.hdiff",
                            old_hash,
                            file.xxh.as_ref().unwrap()
                        ));
                        let compressed_path =
                            output_dir.join(format!("{}_{}", old_hash, file.xxh.as_ref().unwrap()));
                        println!(
                            "Generating diff for {:?} to {output_path:?}",
                            file.file_name
                        );
                        // read old_data and new_data to memory
                        let Some(old_data) = diff_ver.old_bytes(&file.file_name, is_updater).await
                        else {
                            println!(
                                "File {:?} old bytes unavailable in diff_ver, skipped",
                                file.file_name
                            );
                            return None;
                        };
                        // 新数据必须读本任务的真实输入（-u 指定的 updater 取已剥签名的规范化字节），
                        // 而不是 input_dir 下同名或改名的文件。
                        let new_data = if is_updater {
                            canonical_updater
                                .as_deref()
                                .cloned()
                                .expect("updater task without canonical updater bytes")
                        } else {
                            tokio::fs::read(&task.source_path)
                                .await
                                .expect("failed to read new data")
                        };
                        let output_file = std::fs::File::create(&output_path)
                            .expect("failed to create output file");
                        tokio::task::spawn_blocking(move || {
                            // create output file
                            safe_create_single_patch(&new_data, &old_data, output_file, 7)
                        })
                        .await
                        .expect("failed to create diff")
                        .expect("failed to create diff");
                        // compress diff file
                        let reader = tokio::fs::File::open(&output_path)
                            .await
                            .expect("failed to open diff file");
                        let reader = tokio::io::BufReader::new(reader);
                        let mut encoder =
                            ZstdEncoder::with_quality(reader, async_compression::Level::Best);
                        let mut writer = tokio::fs::File::create(&compressed_path)
                            .await
                            .expect("failed to create compressed diff file");
                        tokio::io::copy(&mut encoder, &mut writer)
                            .await
                            .expect("failed to compress diff");
                        // flush writer
                        writer.flush().await.expect("failed to flush writer");
                        // close file
                        drop(writer);
                        let diff_original_size = tokio::fs::metadata(&output_path)
                            .await
                            .expect("failed to get diff size")
                            .len();
                        // delete uncompressed diff
                        tokio::fs::remove_file(&output_path)
                            .await
                            .expect("failed to remove uncompressed diff");
                        // if diff size is 50%+ of new file size, delete diff and skip
                        let diff_size = tokio::fs::metadata(&compressed_path)
                            .await
                            .expect("failed to get diff size")
                            .len();
                        let old_size = old.size;
                        if diff_size > (file.size / 2) {
                            tokio::fs::remove_file(&compressed_path)
                                .await
                                .expect("failed to remove diff");
                            println!("File {:?} diff too large, skipped", file.file_name);
                            return None;
                        }
                        Some(PatchInfo {
                            file_name: file.file_name.clone(),
                            size: diff_original_size,
                            from: PatchSide {
                                md5: None,
                                xxh: Some(old_hash.clone()),
                                size: old_size,
                            },
                            to: PatchSide {
                                md5: None,
                                xxh: Some(file.xxh.clone().unwrap()),
                                size: file.size,
                            },
                        })
                    });
                    while set.len() >= args.zstd_concurrency || last_item {
                        match set.join_next().await {
                            Some(res) => {
                                if let Err(e) = res {
                                    eprintln!("Diff Task Error: {e:?}");
                                    std::process::exit(1);
                                }
                                let res = res.unwrap();
                                if let Some(diff) = res {
                                    diffs.push(diff);
                                }
                            }
                            None => {
                                break;
                            }
                        };
                        pb_main.inc(1);
                    }
                }
                let diff_filelist = diff_ver
                    .file_list()
                    .await
                    .expect("failed to get diff_ver file list");
                println!("Checking for deleted files in {diff_spec}...");
                for file in diff_filelist.iter() {
                    // check if file exists in current metadata
                    if !task_metas.iter().any(|x| x.file_name == *file) {
                        // file not found in current metadata, add to deletes
                        println!("File {file:?} not found in current metadata, added to deletes");
                        deletes.push(file.clone());
                    }
                }
            }
            repometa.deletes = deletes;
            // 生成打包优化信息（在移动 diffs 之前）
            let packing_info = generate_packing_info(&tasks, &diffs, &old_versions).await;

            repometa.patches = diffs;
            repometa.packing_info = packing_info;

            // write metadata again
            let metadata_str =
                serde_json::to_string(&repometa).expect("failed to serialize metadata");
            tokio::fs::write(&args.output_metadata, metadata_str)
                .await
                .expect("failed to write metadata");
        }
    } else {
        // 即使没有diff版本，也生成基础的packing_info
        println!("Generating packing info for first release...");
        let empty_diffs = Vec::new();
        let empty_diff_vers = Vec::new();
        let packing_info = generate_packing_info(&tasks, &empty_diffs, &empty_diff_vers).await;
        repometa.packing_info = packing_info;

        // write metadata again
        let metadata_str = serde_json::to_string(&repometa).expect("failed to serialize metadata");
        tokio::fs::write(&args.output_metadata, metadata_str)
            .await
            .expect("failed to write metadata");
    }
    println!("Done");
}

async fn generate_packing_info(
    tasks: &[GenTask],
    patches: &[PatchInfo],
    diff_vers: &[Arc<OldVersion>],
) -> Vec<Vec<String>> {
    let metadata_with_installer: Vec<FileMeta> = tasks.iter().map(|t| t.meta.clone()).collect();
    let mut packing_info = vec![
        Vec::new(), // [0] 大文件
        Vec::new(), // [1] 没有更新的小文件
        Vec::new(), // [2] 有变化或新增的小文件
        Vec::new(), // [3] 小patch
        Vec::new(), // [4] 大patch
    ];

    // 收集变化文件的hash集合
    let mut changed_hashes = HashSet::new();
    let mut new_hashes = HashSet::new();

    if !diff_vers.is_empty() {
        // 分析每个文件的变化状态
        for task in tasks {
            let file = &task.meta;
            let hash = file.xxh.as_ref().unwrap();

            // 检查文件是否存在于旧版本
            let mut found_in_old = false;
            let mut hash_changed = false;

            for diff_ver in diff_vers {
                if let Some(old) = diff_ver.old_info(&file.file_name, task.is_updater).await {
                    found_in_old = true;
                    if old.hash != *hash {
                        hash_changed = true;
                    }
                    break;
                }
            }

            if !found_in_old {
                new_hashes.insert(hash.clone());
            } else if hash_changed {
                changed_hashes.insert(hash.clone());
            }
        }
    } else {
        // 没有diff版本，所有文件都是新增
        for file in metadata_with_installer.iter() {
            new_hashes.insert(file.xxh.as_ref().unwrap().clone());
        }
    }

    // 分类原始文件
    for file in metadata_with_installer.iter() {
        let hash = file.xxh.as_ref().unwrap();

        if file.size > 1024 * 1024 {
            packing_info[0].push(hash.clone()); // 大文件
        } else if new_hashes.contains(hash) || changed_hashes.contains(hash) {
            packing_info[2].push(hash.clone()); // 有变化的小文件
        } else {
            packing_info[1].push(hash.clone()); // 没有更新的小文件
        }
    }

    // 分类patch文件
    for patch in patches {
        let patch_name = format!(
            "{}_{}",
            patch.from.xxh.as_ref().unwrap(),
            patch.to.xxh.as_ref().unwrap()
        );
        if patch.size > 1024 * 1024 {
            packing_info[4].push(patch_name); // 大patch
        } else {
            packing_info[3].push(patch_name); // 小patch
        }
    }

    println!("Packing info generated:");
    println!("  Large files: {}", packing_info[0].len());
    println!("  Unchanged small files: {}", packing_info[1].len());
    println!("  Changed small files: {}", packing_info[2].len());
    println!("  Small patches: {}", packing_info[3].len());
    println!("  Large patches: {}", packing_info[4].len());

    packing_info
}

#[cfg(test)]
mod tests {
    use super::{filter_updater_from_metadata, read_canonical_updater};
    use crate::{
        old_version::{canonicalize_updater_bytes, xxh_of},
        pack::{gen_index_header, test_pe},
        utils::metadata::FileMeta,
    };

    fn sample_online_updater() -> Vec<u8> {
        let mut base = test_pe::mock_pe32plus_base();
        let zero_layout = gen_index_header(0, 0, 0, 0, 0);
        base[0x4E..0x4E + zero_layout.len()].copy_from_slice(&zero_layout);
        let mut cfg = b"!IN\0".to_vec();
        cfg.extend((7u16).to_be_bytes());
        cfg.extend(b"\0CONFIG");
        let body = br#"{"appName":"Demo"}"#;
        cfg.extend((body.len() as u32).to_be_bytes());
        cfg.extend(body);
        base.extend_from_slice(&cfg);
        base
    }

    #[test]
    fn canonicalize_updater_strips_signature_and_matches_unsigned() {
        let unsigned = sample_online_updater();
        let mut signed = unsigned.clone();
        test_pe::mock_sign_pe(&mut signed, 0x5566_7788, 40);

        assert_eq!(
            canonicalize_updater_bytes(signed),
            canonicalize_updater_bytes(unsigned.clone())
        );
        assert_eq!(canonicalize_updater_bytes(unsigned.clone()), unsigned);
    }

    #[tokio::test]
    async fn signed_updater_inside_input_dir_is_removed_from_metadata() {
        let dir = std::env::temp_dir().join(format!("kachina-gen-sign-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let unsigned = sample_online_updater();
        let mut signed = unsigned.clone();
        test_pe::mock_sign_pe(&mut signed, 0x99AA_BBCC, 48);
        let updater_path = dir.join("updater.exe");
        std::fs::write(&updater_path, &signed).unwrap();

        let (canonical, raw_xxh) = read_canonical_updater(&updater_path).await.unwrap();
        let installer_xxh = xxh_of(&canonical);
        assert_ne!(installer_xxh, raw_xxh);

        let mut metadata = vec![
            FileMeta {
                file_name: "updater.exe".into(),
                size: signed.len() as u64,
                md5: None,
                xxh: Some(raw_xxh.clone()),
                installer: None,
            },
            FileMeta {
                file_name: "app.exe".into(),
                size: 123,
                md5: None,
                xxh: Some("otherhash".into()),
                installer: None,
            },
        ];
        filter_updater_from_metadata(&mut metadata, &installer_xxh, &raw_xxh);
        assert_eq!(metadata.len(), 1);
        assert_eq!(metadata[0].file_name, "app.exe");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
