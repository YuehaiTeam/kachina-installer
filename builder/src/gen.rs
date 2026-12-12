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
    cli::{DiffLimit, GenArgs},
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

/// 补丁保留判定：硬兜底 diff_comp < target_comp 与全部 --diff-max 上限取最严。
/// 返回 (是否保留, 最严上限字节数)。
fn diff_keep_decision(diff_comp: u64, target_comp: u64, limits: &[DiffLimit]) -> (bool, u64) {
    let mut allowed = target_comp.saturating_sub(1);
    for limit in limits {
        allowed = allowed.min(limit.cap_bytes(target_comp));
    }
    (diff_comp <= allowed, allowed)
}

/// 生效的 --diff-max 列表：未显式传入时默认等价于单个 50%
fn effective_diff_limits(args: &[DiffLimit]) -> Vec<DiffLimit> {
    if args.is_empty() {
        vec![DiffLimit::Percent(50.0)]
    } else {
        args.to_vec()
    }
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
            // 未显式传 --diff-max 时默认等价于单个 50%；显式传入则不再叠加默认
            let diff_limits: Arc<Vec<DiffLimit>> = Arc::new(effective_diff_limits(&args.diff_max));
            // 跨 -d 版本去重：同一 (old_hash, new_hash) 只尝试一次（含被淘汰的），
            // 既不重复跑 hdiff/zstd、避免并发写同一临时文件，也不重复写 PatchInfo
            let seen_pairs: Arc<std::sync::Mutex<HashSet<(String, String)>>> =
                Arc::new(std::sync::Mutex::new(HashSet::new()));
            let diff_min_size = args.diff_min_size;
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
                    let diff_limits = diff_limits.clone();
                    let seen_pairs = seen_pairs.clone();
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
                        // 小于 --diff-min-size 的文件跳过（0 表示不按大小跳过）
                        if file.size < diff_min_size {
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
                        // 跨版本 pair 去重：先占位再计算，并发重复直接跳过
                        {
                            let pair = (old_hash.clone(), file.xxh.clone().unwrap());
                            let mut seen = seen_pairs.lock().unwrap();
                            if !seen.insert(pair) {
                                println!(
                                    "File {:?} diff pair already attempted, skipped",
                                    file.file_name
                                );
                                return None;
                            }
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
                        // 淘汰判定一律对比压缩后字节数：output_dir/<new_hash> 即
                        // 压缩后新文件（第一阶段已写入，含帧复用），patch 侧为压缩补丁
                        let diff_comp = tokio::fs::metadata(&compressed_path)
                            .await
                            .expect("failed to get diff size")
                            .len();
                        let target_comp = tokio::fs::metadata(
                            output_dir.join(file.xxh.as_ref().unwrap()),
                        )
                        .await
                        .expect("failed to get compressed target size")
                        .len();
                        let (kept, allowed) =
                            diff_keep_decision(diff_comp, target_comp, &diff_limits);
                        let pct = if target_comp > 0 {
                            diff_comp as f64 * 100.0 / target_comp as f64
                        } else {
                            f64::INFINITY
                        };
                        if !kept {
                            tokio::fs::remove_file(&compressed_path)
                                .await
                                .expect("failed to remove diff");
                            println!(
                                "Diff {:?}: {} / {} ({:.1}%, limit {}) -> skipped",
                                file.file_name, diff_comp, target_comp, pct, allowed
                            );
                            return None;
                        }
                        println!(
                            "Diff {:?}: {} / {} ({:.1}%, saved {}) -> kept",
                            file.file_name,
                            diff_comp,
                            target_comp,
                            pct,
                            target_comp - diff_comp
                        );
                        let old_size = old.size;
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

    mod diff_cutoff {
        use super::super::{diff_keep_decision, effective_diff_limits, gen_cli};
        use crate::cli::{DiffLimit, GenArgs};
        use crate::utils::metadata::RepoMetadata;
        use std::path::{Path, PathBuf};

        fn pct(p: f64) -> DiffLimit {
            DiffLimit::Percent(p)
        }
        fn abs(b: u64) -> DiffLimit {
            DiffLimit::Bytes(b)
        }

        #[test]
        fn decision_hard_floor_always_applies() {
            // diff_comp >= target_comp 即使 100% 或超大绝对体积也必须淘汰
            for limits in [vec![pct(100.0)], vec![abs(u64::MAX / 2)]] {
                let (kept, _) = diff_keep_decision(1000, 1000, &limits);
                assert!(!kept, "equal sizes must be dropped: {limits:?}");
                let (kept, _) = diff_keep_decision(1200, 1000, &limits);
                assert!(!kept, "larger diff must be dropped: {limits:?}");
                let (kept, _) = diff_keep_decision(999, 1000, &limits);
                assert!(kept, "strictly smaller diff is kept under 100%: {limits:?}");
            }
        }

        #[test]
        fn decision_percent_applies_to_compressed_target() {
            // 50% of compressed target 1000 -> cap 500
            let (kept, allowed) = diff_keep_decision(500, 1000, &[pct(50.0)]);
            assert!(kept && allowed == 500);
            let (kept, _) = diff_keep_decision(501, 1000, &[pct(50.0)]);
            assert!(!kept);
            // 33.5% 精度：floor(1000 * 33.5 / 100) = 335
            let (_, allowed) = diff_keep_decision(0, 1000, &[pct(33.5)]);
            assert_eq!(allowed, 335);
        }

        #[test]
        fn decision_abs_only_does_not_stack_default_percent() {
            // 只传 10M 绝对体积：60% 的压缩比例仍保留（不叠加默认 50%）
            let (kept, _) = diff_keep_decision(600, 1000, &[abs(10 * 1024 * 1024)]);
            assert!(kept, "abs-only must not apply default 50%");
        }

        #[test]
        fn decision_multiple_limits_and_strictest() {
            // 50% cap=500，abs 400 更严 -> allowed=400
            let (_, allowed) = diff_keep_decision(0, 1000, &[pct(50.0), abs(400)]);
            assert_eq!(allowed, 400);
            let (kept, _) = diff_keep_decision(450, 1000, &[pct(50.0), abs(400)]);
            assert!(!kept, "must satisfy the strictest limit");
            let (kept, _) = diff_keep_decision(400, 1000, &[pct(50.0), abs(400)]);
            assert!(kept);
            // 反向：abs 宽松、percent 更严
            let (_, allowed) = diff_keep_decision(0, 1000, &[pct(50.0), abs(900)]);
            assert_eq!(allowed, 500);
        }

        #[test]
        fn effective_limits_default_is_50_percent() {
            assert_eq!(effective_diff_limits(&[]), vec![pct(50.0)]);
            assert_eq!(effective_diff_limits(&[abs(5)]), vec![abs(5)]);
        }

        // ---------- integration fixtures ----------

        fn xorshift_bytes(seed: u64, len: usize) -> Vec<u8> {
            let mut state = seed.max(1);
            let mut out = Vec::with_capacity(len);
            while out.len() < len {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                out.extend_from_slice(&state.to_le_bytes());
            }
            out.truncate(len);
            out
        }

        fn tempdir(tag: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!(
                "kachina-gen-test-{}-{}",
                tag,
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        async fn run_gen(
            new_dir: &Path,
            old_dirs: &[&Path],
            diff_max: Vec<DiffLimit>,
            diff_min_size: u64,
        ) -> (RepoMetadata, PathBuf) {
            let out = tempdir("out");
            let meta = out.join("meta.json");
            let cas = out.join("cas");
            let args = GenArgs {
                input_dir: new_dir.to_path_buf(),
                output_metadata: meta.clone(),
                output_dir: cas,
                repo: "test".into(),
                tag: "t".into(),
                diff_vers: Some(
                    old_dirs
                        .iter()
                        .map(|p| p.to_string_lossy().to_string())
                        .collect(),
                ),
                diff_ignore: None,
                updater: None,
                updater_name: None,
                zstd_concurrency: 2,
                diff_max,
                diff_min_size,
            };
            gen_cli(args).await;
            let text = std::fs::read_to_string(&meta).unwrap();
            (serde_json::from_str(&text).unwrap(), out)
        }

        #[tokio::test]
        async fn highly_compressible_large_diff_dropped_at_default() {
            // 2MB 几乎全零（压缩后极小），中间嵌入 400KB 随机块：
            // 压缩补丁体积占压缩后新文件 ~95%+，默认 50% 必须淘汰；
            // 而按旧基准（未压缩原文一半 1MB）它会被错误保留。
            let old_dir = tempdir("old");
            let new_dir = tempdir("new");
            let size = 2 * 1024 * 1024;
            std::fs::write(old_dir.join("big.bin"), vec![0u8; size]).unwrap();
            let mut new_bytes = vec![0u8; size];
            let rand = xorshift_bytes(42, 400 * 1024);
            new_bytes[1024 * 1024..1024 * 1024 + rand.len()].copy_from_slice(&rand);
            std::fs::write(new_dir.join("big.bin"), &new_bytes).unwrap();

            let (meta, _out) = run_gen(&new_dir, &[&old_dir], vec![], 1024 * 1024).await;
            assert!(
                meta.patches.iter().all(|p| p.file_name != "big.bin"),
                "high compressed-ratio diff must be dropped at default 50%"
            );
        }

        #[tokio::test]
        async fn hard_floor_drops_full_rewrite_even_with_large_limits() {
            // 完全不相关的随机内容：压缩补丁 >= 压缩全量，即使放宽阈值也必须淘汰
            let old_dir = tempdir("old");
            let new_dir = tempdir("new");
            let size = 1024 * 1024 + 12345;
            std::fs::write(old_dir.join("app.bin"), xorshift_bytes(7, size)).unwrap();
            std::fs::write(new_dir.join("app.bin"), xorshift_bytes(99, size)).unwrap();

            for limits in [vec![pct(100.0)], vec![abs(u64::MAX / 2)]] {
                let (meta, _out) =
                    run_gen(&new_dir, &[&old_dir], limits.clone(), 1024 * 1024).await;
                assert!(
                    meta.patches.iter().all(|p| p.file_name != "app.bin"),
                    "full-rewrite diff must be dropped even with {limits:?}"
                );
            }
        }

        #[tokio::test]
        async fn small_change_patch_kept() {
            // 不可压缩随机大文件中的 10KB 小改动：补丁极小，必须保留
            let old_dir = tempdir("old");
            let new_dir = tempdir("new");
            let size = 1024 * 1024 + 7777;
            let base = xorshift_bytes(5, size);
            std::fs::write(old_dir.join("app.bin"), &base).unwrap();
            let mut new_bytes = base.clone();
            let patch_region = xorshift_bytes(6, 10 * 1024);
            new_bytes[5000..5000 + patch_region.len()].copy_from_slice(&patch_region);
            std::fs::write(new_dir.join("app.bin"), &new_bytes).unwrap();

            let (meta, _out) = run_gen(&new_dir, &[&old_dir], vec![], 1024 * 1024).await;
            let patches: Vec<_> = meta
                .patches
                .iter()
                .filter(|p| p.file_name == "app.bin")
                .collect();
            assert_eq!(patches.len(), 1, "small-change patch must be kept");
        }

        #[tokio::test]
        async fn duplicate_pairs_across_versions_generate_single_patch() {
            // 两个 -d 版本里同一文件哈希相同：只生成/写入 1 条 PatchInfo
            let old_a = tempdir("olda");
            let old_b = tempdir("oldb");
            let new_dir = tempdir("new");
            let size = 1024 * 1024 + 5555;
            let base = xorshift_bytes(11, size);
            std::fs::write(old_a.join("app.bin"), &base).unwrap();
            std::fs::write(old_b.join("app.bin"), &base).unwrap();
            let mut new_bytes = base.clone();
            let patch_region = xorshift_bytes(12, 4096);
            new_bytes[1000..1000 + patch_region.len()].copy_from_slice(&patch_region);
            std::fs::write(new_dir.join("app.bin"), &new_bytes).unwrap();

            let (meta, _out) = run_gen(&new_dir, &[&old_a, &old_b], vec![], 1024 * 1024).await;
            let count = meta
                .patches
                .iter()
                .filter(|p| p.file_name == "app.bin")
                .count();
            assert_eq!(count, 1, "duplicate (old,new) pair must yield exactly one patch");
        }

        #[tokio::test]
        async fn diff_min_size_controls_skip() {
            let old_dir = tempdir("old");
            let new_dir = tempdir("new");
            // 500KB 文件带小改动
            let size = 500 * 1024;
            let base = xorshift_bytes(21, size);
            std::fs::write(old_dir.join("small.bin"), &base).unwrap();
            let mut new_bytes = base.clone();
            new_bytes[100..200].copy_from_slice(&xorshift_bytes(22, 100));
            std::fs::write(new_dir.join("small.bin"), &new_bytes).unwrap();

            // 默认 1M 下限：跳过
            let (meta, _out) = run_gen(&new_dir, &[&old_dir], vec![], 1024 * 1024).await;
            assert!(meta.patches.is_empty(), "small file must be skipped at 1M floor");

            // 0 = 不按大小跳过：生成补丁
            let (meta, _out) = run_gen(&new_dir, &[&old_dir], vec![], 0).await;
            assert_eq!(
                meta.patches.iter().filter(|p| p.file_name == "small.bin").count(),
                1,
                "min_size 0 must allow small file patches"
            );
        }

        #[tokio::test]
        async fn abs_limit_filters_oversized_patch() {
            // 300KB 随机块变化嵌入 2MB 零文件：压缩补丁与压缩全量都 ~300KB 级，
            // 单独传很小的绝对体积上限应过滤；不传则按硬兜底处理。
            // 此处验证绝对上限过滤语义：用 small-change 夹具 + 极小 abs 上限。
            let old_dir = tempdir("old");
            let new_dir = tempdir("new");
            let size = 1024 * 1024 + 7777;
            let base = xorshift_bytes(31, size);
            std::fs::write(old_dir.join("app.bin"), &base).unwrap();
            let mut new_bytes = base.clone();
            let region = xorshift_bytes(32, 20 * 1024);
            new_bytes[5000..5000 + region.len()].copy_from_slice(&region);
            std::fs::write(new_dir.join("app.bin"), &new_bytes).unwrap();

            // abs 1K 上限：20KB 级补丁必然超过 -> 过滤
            let (meta, _out) = run_gen(&new_dir, &[&old_dir], vec![abs(1024)], 1024 * 1024).await;
            assert!(
                meta.patches.iter().all(|p| p.file_name != "app.bin"),
                "patch exceeding abs limit must be filtered"
            );
            // abs 10M 上限（不叠加默认 50%）：保留
            let (meta, _out) =
                run_gen(&new_dir, &[&old_dir], vec![abs(10 * 1024 * 1024)], 1024 * 1024).await;
            assert_eq!(
                meta.patches.iter().filter(|p| p.file_name == "app.bin").count(),
                1,
                "patch within abs limit must be kept"
            );
        }
    }
}
