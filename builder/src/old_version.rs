//! `gen -d` 的旧版本抽象：解包的目录，或一个安装包。
//! 目录按现状逐文件哈希与读取；安装包从 `\0META` 取哈希与文件清单，
//! 原始字节由内嵌 zstd 帧解码得到，updater 是清布局头后的包头部。

use std::{
    io::Read,
    path::{Path, PathBuf},
};

use fmmap::tokio::{AsyncMmapFile, AsyncMmapFileExt};
use twox_hash::XxHash3_128;

use crate::{
    metadata::deep_get_filelist,
    pack::verify_installer_head,
    pack_format::{
        installer_image_end, normalize_installer_head, parse_pack_layout, payload_end_offset,
        preferred_file_hash, scan_embedded, Embedded, CLEAR_LAYOUT_HEAD_LEN, LAYOUT_SEARCH_LEN,
    },
    utils::{hash::run_hash, metadata::RepoMetadata},
};

pub enum OldVersion {
    Dir(PathBuf),
    Package(Box<PackageOldVersion>),
}

pub struct PackageOldVersion {
    mmap: AsyncMmapFile,
    metadata: RepoMetadata,
    entries: Vec<Embedded>,
    installer_end: usize,
    /// 清布局头后的包头部 xxh 与 metadata.installer.xxh 一致才算持有 updater
    installer_valid: bool,
}

pub struct OldFileInfo {
    pub hash: String,
    pub size: u64,
}

pub fn xxh_of(bytes: &[u8]) -> String {
    let mut hasher = XxHash3_128::new();
    hasher.write(bytes);
    format!("{:x}", hasher.finish_128())
}

/// 将在线包/更新器字节规范化为无签名镜像：先截断到 `\0CONFIG`（及可选 `\0IMAGE`）末尾
/// 剥掉尾部对齐补零与 Authenticode 签名表，再清零布局头、PE `CheckSum` 与安全目录项，
/// 使 `gen -u`、`OldVersion::Dir` 与客户端落盘口径一致。
pub(crate) fn canonicalize_updater_bytes(mut bytes: Vec<u8>) -> Vec<u8> {
    let end = installer_image_end(&bytes).unwrap_or_else(|| payload_end_offset(&bytes));
    bytes.truncate(end);
    let head_len = bytes.len().min(CLEAR_LAYOUT_HEAD_LEN);
    normalize_installer_head(&mut bytes[..head_len]);
    bytes
}

fn decode_frame(frame: &[u8]) -> Option<Vec<u8>> {
    zstd::decode_all(frame).ok()
}

/// 流式解压 `frame` 并计算解压后字节数与 xxh3-128，不把原文整体装入堆内存。
/// 指定 `max_size` 时，累计解码长度超过上限立即中止。
fn decode_xxh_and_size(frame: &[u8], max_size: Option<u64>) -> Option<(u64, String)> {
    let mut decoder = zstd::Decoder::new(frame).ok()?;
    let mut hasher = XxHash3_128::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = decoder.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        total = total.checked_add(n as u64)?;
        if max_size.is_some_and(|limit| total > limit) {
            return None;
        }
        hasher.write(&buf[..n]);
    }
    Some((total, format!("{:x}", hasher.finish_128())))
}

impl OldVersion {
    pub async fn open(spec: &str) -> Result<OldVersion, String> {
        let path = Path::new(spec);
        let meta = tokio::fs::metadata(path)
            .await
            .map_err(|e| format!("diff version {spec} is unreadable: {e}"))?;
        if meta.is_dir() {
            return Ok(OldVersion::Dir(path.to_path_buf()));
        }
        PackageOldVersion::open(path)
            .await
            .map(|p| OldVersion::Package(Box::new(p)))
    }

    /// 旧版本里 `file_name` 的 xxh 与大小；不存在时返回 `None`。
    pub async fn old_info(&self, file_name: &str, is_updater: bool) -> Option<OldFileInfo> {
        match self {
            OldVersion::Dir(dir) => {
                let path = dir.join(file_name);
                if !path.exists() {
                    return None;
                }
                if is_updater {
                    let canonical = canonicalize_updater_bytes(tokio::fs::read(&path).await.ok()?);
                    return Some(OldFileInfo {
                        hash: xxh_of(&canonical),
                        size: canonical.len() as u64,
                    });
                }
                let hash = run_hash("xxh", path.to_str()?).await.ok()?;
                let size = tokio::fs::metadata(&path).await.ok()?.len();
                Some(OldFileInfo { hash, size })
            }
            OldVersion::Package(package) => package.old_info(file_name, is_updater),
        }
    }

    /// 旧版本里 `file_name` 的原始字节；不存在或不可解码时返回 `None`。
    pub async fn old_bytes(&self, file_name: &str, is_updater: bool) -> Option<Vec<u8>> {
        match self {
            OldVersion::Dir(dir) => {
                let bytes = tokio::fs::read(dir.join(file_name)).await.ok()?;
                if is_updater {
                    Some(canonicalize_updater_bytes(bytes))
                } else {
                    Some(bytes)
                }
            }
            OldVersion::Package(package) => package.old_bytes(file_name, is_updater),
        }
    }

    /// 旧版本的文件清单（`/` 分隔的相对路径），用于计算 deletes。
    pub async fn file_list(&self) -> Result<Vec<String>, String> {
        match self {
            OldVersion::Dir(dir) => deep_get_filelist(&dir.clone()).await,
            OldVersion::Package(package) => Ok(package
                .metadata
                .hashed
                .iter()
                .map(|f| f.file_name.clone())
                .collect()),
        }
    }

    /// 名为 `hash_name` 的内嵌压缩帧，通过验证（恰好一个占满条目的 zstd 帧、
    /// 解码后大小与 xxh 符合预期）时借用 mmap 切片原样返回。只有安装包能提供。
    pub fn verified_frame(
        &self,
        hash_name: &str,
        expected_size: u64,
        expected_xxh: &str,
    ) -> Option<&[u8]> {
        let OldVersion::Package(package) = self else {
            return None;
        };
        package.verified_frame(hash_name, expected_size, expected_xxh)
    }
}

impl PackageOldVersion {
    async fn open(path: &Path) -> Result<PackageOldVersion, String> {
        let mmap = AsyncMmapFile::open(path)
            .await
            .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
        let bytes = mmap.as_slice();
        let head_len = bytes.len().min(LAYOUT_SEARCH_LEN);
        let layout = parse_pack_layout(&bytes[..head_len]).ok_or_else(|| {
            format!(
                "{} is not a kachina installer package: no pack layout",
                path.display()
            )
        })?;
        let entries = scan_embedded(bytes);
        let meta_entry = entries.iter().find(|e| e.name == "\0META").ok_or_else(|| {
            format!(
                "{} is not a kachina installer package: no \\0META",
                path.display()
            )
        })?;
        let metadata: RepoMetadata =
            serde_json::from_slice(&bytes[meta_entry.offset..meta_entry.offset + meta_entry.size])
                .map_err(|e| format!("{} has unparsable \\0META: {e}", path.display()))?;
        let installer_end = (layout.base_end as usize)
            .checked_add(layout.config_len as usize)
            .and_then(|v| v.checked_add(layout.theme_len as usize))
            .ok_or_else(|| format!("{} has overflowing pack layout header", path.display()))?;

        let installer_valid = metadata
            .installer
            .as_ref()
            .filter(|i| (i.xxh.is_some() || i.md5.is_some()) && installer_end <= bytes.len())
            .is_some_and(|i| verify_installer_head(&[&bytes[..installer_end]], i).is_ok());

        Ok(PackageOldVersion {
            mmap,
            metadata,
            entries,
            installer_end,
            installer_valid,
        })
    }

    fn bytes(&self) -> &[u8] {
        self.mmap.as_slice()
    }

    fn frame_bytes(&self, hash_name: &str) -> Option<&[u8]> {
        let entry = self.entries.iter().find(|e| e.name == hash_name)?;
        let bytes = self.bytes();
        entry
            .offset
            .checked_add(entry.size)
            .filter(|end| *end <= bytes.len())
            .map(|end| &bytes[entry.offset..end])
    }

    fn old_info(&self, file_name: &str, is_updater: bool) -> Option<OldFileInfo> {
        if is_updater {
            if !self.installer_valid {
                return None;
            }
            let installer = self.metadata.installer.as_ref()?;
            let hash = match installer.xxh.as_ref() {
                Some(xxh) => xxh.clone(),
                None => xxh_of(&cleared_head(self.bytes(), self.installer_end)),
            };
            return Some(OldFileInfo {
                hash,
                size: installer.size,
            });
        }
        let file = self
            .metadata
            .hashed
            .iter()
            .find(|f| f.file_name == file_name)?;
        if let Some(xxh) = file.xxh.as_ref() {
            return Some(OldFileInfo {
                hash: xxh.clone(),
                size: file.size,
            });
        }
        // 只有 md5 的条目：流式解码帧算出 xxh
        let hash_name = preferred_file_hash(&file.md5, &file.xxh)?;
        let frame = self.frame_bytes(hash_name)?;
        let (_, hash) = decode_xxh_and_size(frame, None)?;
        Some(OldFileInfo {
            hash,
            size: file.size,
        })
    }

    fn old_bytes(&self, file_name: &str, is_updater: bool) -> Option<Vec<u8>> {
        if is_updater {
            if !self.installer_valid || self.installer_end > self.bytes().len() {
                return None;
            }
            return Some(cleared_head(self.bytes(), self.installer_end));
        }
        let file = self
            .metadata
            .hashed
            .iter()
            .find(|f| f.file_name == file_name)?;
        let hash_name = preferred_file_hash(&file.md5, &file.xxh)?;
        decode_frame(self.frame_bytes(hash_name)?)
    }

    fn verified_frame(
        &self,
        hash_name: &str,
        expected_size: u64,
        expected_xxh: &str,
    ) -> Option<&[u8]> {
        let frame = self.frame_bytes(hash_name)?;
        // 恰好一个 zstd 帧且占满整个条目（无尾随字节、无拼接帧）
        if zstd::zstd_safe::find_frame_compressed_size(frame).ok()? != frame.len() {
            return None;
        }
        let (size, xxh) = decode_xxh_and_size(frame, Some(expected_size))?;
        if size != expected_size || xxh != expected_xxh {
            return None;
        }
        Some(frame)
    }
}

/// 包头部 `[0..installer_end]` 的副本，前 `CLEAR_LAYOUT_HEAD_LEN` 字节内的布局字段、
/// PE `CheckSum` 与安全目录项已清零，与 updater 写出时的口径一致。
fn cleared_head(bytes: &[u8], installer_end: usize) -> Vec<u8> {
    let mut head = bytes[..installer_end].to_vec();
    let clear_len = head.len().min(CLEAR_LAYOUT_HEAD_LEN);
    normalize_installer_head(&mut head[..clear_len]);
    head
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        pack::gen_index_header,
        utils::metadata::{FileMeta, InstallerInfo},
    };

    fn tlv(name: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = b"!IN\0".to_vec();
        out.extend((name.len() as u16).to_be_bytes());
        out.extend(name);
        out.extend((body.len() as u32).to_be_bytes());
        out.extend(body);
        out
    }

    struct Fixture {
        dir: PathBuf,
        package: PathBuf,
        content_a: Vec<u8>,
        frame_a: Vec<u8>,
        xxh_a: String,
        content_b: Vec<u8>,
        xxh_b: String,
        md5_only_content: Vec<u8>,
        md5_only_xxh: String,
        installer_xxh: String,
    }

    /// 构造合法安装包：带布局头的 base + \0CONFIG + \0META +
    /// 三个数据条目（a.txt 为 level 1 压缩帧，sub/b.txt 带尾随字节，
    /// md5only.txt 的 metadata 只有 md5）。不依赖 Windows PE，全平台可运行。
    async fn build_fixture() -> Fixture {
        let dir = std::env::temp_dir().join(format!("kachina-oldver-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let base_end = 512usize;
        let config_tlv = tlv(
            b"\0CONFIG",
            br#"{"windowTitle":"Demo Title","appName":"DemoApp"}"#,
        );

        // 先以全零布局头构造 updater 基准字节并计算 installer_xxh
        let mut updater_bytes = vec![0x5Au8; base_end];
        let zero_layout = gen_index_header(0, 0, 0, 0, 0);
        updater_bytes[64..64 + zero_layout.len()].copy_from_slice(&zero_layout);
        updater_bytes.extend_from_slice(&config_tlv);
        let installer_xxh = xxh_of(&updater_bytes);

        // a.txt：level 1 压缩的合法帧
        let content_a: Vec<u8> = (0..200_000u32).flat_map(|i| i.to_le_bytes()).collect();
        let xxh_a = xxh_of(&content_a);
        let frame_a = zstd::encode_all(content_a.as_slice(), 1).unwrap();

        // b.txt：合法帧加尾随字节
        let content_b: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let xxh_b = xxh_of(&content_b);
        let mut frame_b = zstd::encode_all(content_b.as_slice(), 1).unwrap();
        frame_b.extend_from_slice(b"trailing-garbage");

        // md5only.txt：metadata 只有 md5，帧按 md5 命名
        let md5_only_content: Vec<u8> = (0..50_000u32).map(|i| (i % 13) as u8).collect();
        let md5_only_xxh = xxh_of(&md5_only_content);
        let md5_only_md5 = chksum_md5::hash(&md5_only_content).to_hex_lowercase();
        let frame_md5 = zstd::encode_all(md5_only_content.as_slice(), 1).unwrap();

        let metadata = RepoMetadata {
            repo_name: "Demo".into(),
            tag_name: "v1".into(),
            hashed: vec![
                FileMeta {
                    file_name: "a.txt".into(),
                    size: content_a.len() as u64,
                    md5: None,
                    xxh: Some(xxh_a.clone()),
                    installer: None,
                },
                FileMeta {
                    file_name: "sub/b.txt".into(),
                    size: content_b.len() as u64,
                    md5: None,
                    xxh: Some(xxh_b.clone()),
                    installer: None,
                },
                FileMeta {
                    file_name: "md5only.txt".into(),
                    size: md5_only_content.len() as u64,
                    md5: Some(md5_only_md5.clone()),
                    xxh: None,
                    installer: None,
                },
            ],
            patches: vec![],
            installer: Some(InstallerInfo {
                size: updater_bytes.len() as u64,
                md5: None,
                xxh: Some(installer_xxh.clone()),
            }),
            deletes: vec![],
            packing_info: vec![],
            data_split_hint: None,
        };
        let meta_tlv = tlv(b"\0META", &serde_json::to_vec(&metadata).unwrap());

        let mut pkg = vec![0x5Au8; base_end];
        let layout = gen_index_header(
            base_end as u32,
            config_tlv.len() as u32,
            0,
            0,
            meta_tlv.len() as u32,
        );
        pkg[64..64 + layout.len()].copy_from_slice(&layout);
        pkg.extend_from_slice(&config_tlv);
        pkg.extend_from_slice(&meta_tlv);
        pkg.extend_from_slice(&tlv(xxh_a.as_bytes(), &frame_a));
        pkg.extend_from_slice(&tlv(xxh_b.as_bytes(), &frame_b));
        pkg.extend_from_slice(&tlv(md5_only_md5.as_bytes(), &frame_md5));

        let package = dir.join("offline.exe");
        std::fs::write(&package, &pkg).unwrap();

        Fixture {
            dir,
            package,
            content_a,
            frame_a,
            xxh_a,
            content_b,
            xxh_b,
            md5_only_content,
            md5_only_xxh,
            installer_xxh,
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn open(fixture: &Fixture) -> OldVersion {
        OldVersion::open(fixture.package.to_str().unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn hash_list_and_bytes_come_from_metadata() {
        let fixture = build_fixture().await;
        let old = open(&fixture).await;

        let info = old.old_info("a.txt", false).await.unwrap();
        assert_eq!(info.hash, fixture.xxh_a);
        assert_eq!(info.size, fixture.content_a.len() as u64);
        assert!(old.old_info("missing.txt", false).await.is_none());

        assert_eq!(
            old.old_bytes("a.txt", false).await.unwrap(),
            fixture.content_a
        );

        let list = old.file_list().await.unwrap();
        assert_eq!(list, vec!["a.txt", "sub/b.txt", "md5only.txt"]);

        // 只有 md5 的条目：解码帧算出 xxh
        let info = old.old_info("md5only.txt", false).await.unwrap();
        assert_eq!(info.hash, fixture.md5_only_xxh);
        assert_eq!(
            old.old_bytes("md5only.txt", false).await.unwrap(),
            fixture.md5_only_content
        );
    }

    #[tokio::test]
    async fn updater_head_cleared_and_accepted_when_xxh_matches() {
        let fixture = build_fixture().await;
        let old = open(&fixture).await;

        let info = old.old_info("updater.exe", true).await.unwrap();
        assert_eq!(info.hash, fixture.installer_xxh);
        let bytes = old.old_bytes("updater.exe", true).await.unwrap();
        // 头部清布局后的 xxh 与 metadata.installer.xxh 一致
        assert_eq!(xxh_of(&bytes), fixture.installer_xxh);
        // updater 不在文件清单里：包不知道它的安装名
        assert!(!old
            .file_list()
            .await
            .unwrap()
            .iter()
            .any(|f| f == "updater.exe"));
    }

    #[tokio::test]
    async fn updater_absent_when_head_xxh_mismatches() {
        let fixture = build_fixture().await;
        // 破坏头部最后一字节（配置区），清布局后的 xxh 不再匹配
        let broken = fixture.dir.join("broken.exe");
        std::fs::copy(&fixture.package, &broken).unwrap();
        let mut bytes = std::fs::read(&broken).unwrap();
        let layout = parse_pack_layout(&bytes[..LAYOUT_SEARCH_LEN]).unwrap();
        let installer_end =
            layout.base_end as usize + layout.config_len as usize + layout.theme_len as usize;
        bytes[installer_end - 1] ^= 0xFF;
        std::fs::write(&broken, &bytes).unwrap();

        let old = OldVersion::open(broken.to_str().unwrap()).await.unwrap();
        assert!(old.old_info("updater.exe", true).await.is_none());
        assert!(old.old_bytes("updater.exe", true).await.is_none());
        // 普通文件不受影响
        assert!(old.old_info("a.txt", false).await.is_some());
    }

    #[tokio::test]
    async fn frame_reuse_copies_level1_frame_verbatim() {
        let fixture = build_fixture().await;
        let old = open(&fixture).await;

        let frame = old
            .verified_frame(
                &fixture.xxh_a,
                fixture.content_a.len() as u64,
                &fixture.xxh_a,
            )
            .unwrap();
        // level 1 压缩的帧原样返回：逐字节相等证明没有重新压缩
        assert_eq!(frame, fixture.frame_a);
    }

    #[tokio::test]
    async fn frames_with_trailing_bytes_or_mismatch_are_rejected() {
        let fixture = build_fixture().await;
        let old = open(&fixture).await;

        // 尾随字节：整个条目不是一个完整帧
        assert!(old
            .verified_frame(
                &fixture.xxh_b,
                fixture.content_b.len() as u64,
                &fixture.xxh_b
            )
            .is_none());
        // 大小不匹配
        assert!(old
            .verified_frame(
                &fixture.xxh_a,
                fixture.content_a.len() as u64 + 1,
                &fixture.xxh_a
            )
            .is_none());
        // 哈希不匹配
        assert!(old
            .verified_frame(&fixture.xxh_a, fixture.content_a.len() as u64, "deadbeef")
            .is_none());
        // 不存在的条目
        assert!(old
            .verified_frame(
                "nonexistent",
                fixture.content_a.len() as u64,
                &fixture.xxh_a
            )
            .is_none());
    }

    #[tokio::test]
    async fn corrupted_frame_is_rejected() {
        let fixture = build_fixture().await;
        // 包内 a.txt 的帧中间翻转若干字节，zstd 解码失败
        let broken = fixture.dir.join("corrupted.exe");
        std::fs::copy(&fixture.package, &broken).unwrap();
        let mut bytes = std::fs::read(&broken).unwrap();
        let entries = scan_embedded(&bytes);
        let entry = entries.iter().find(|e| e.name == fixture.xxh_a).unwrap();
        let mid = entry.offset + entry.size / 2;
        for byte in bytes.iter_mut().skip(mid).take(8) {
            *byte ^= 0xFF;
        }
        std::fs::write(&broken, &bytes).unwrap();

        let old = OldVersion::open(broken.to_str().unwrap()).await.unwrap();
        assert!(old
            .verified_frame(
                &fixture.xxh_a,
                fixture.content_a.len() as u64,
                &fixture.xxh_a
            )
            .is_none());
    }

    #[tokio::test]
    async fn non_package_file_is_a_hard_error() {
        let dir = std::env::temp_dir().join(format!("kachina-oldver-bad-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("not-a-package.exe");
        std::fs::write(&file, b"plain bytes, not a package").unwrap();
        let err = match OldVersion::open(file.to_str().unwrap()).await {
            Ok(_) => panic!("expected a hard error for a non-package file"),
            Err(err) => err,
        };
        assert!(err.contains("not a kachina installer package"), "{err}");
        assert!(err.contains("not-a-package.exe"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn directory_old_version_reads_from_disk() {
        let dir = std::env::temp_dir().join(format!("kachina-oldver-dir-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let content = b"dir file content".to_vec();
        std::fs::write(dir.join("a.txt"), &content).unwrap();
        let old = OldVersion::open(dir.to_str().unwrap()).await.unwrap();
        let info = old.old_info("a.txt", false).await.unwrap();
        assert_eq!(info.hash, xxh_of(&content));
        assert_eq!(old.old_bytes("a.txt", false).await.unwrap(), content);
        assert_eq!(old.file_list().await.unwrap(), vec!["a.txt"]);
        // 目录不提供可复用的帧
        assert!(old
            .verified_frame(&info.hash, info.size, &info.hash)
            .is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn signed_offline_package_normalizes_updater_head() {
        let dir =
            std::env::temp_dir().join(format!("kachina-oldver-sign-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let base = crate::pack::test_pe::mock_pe32plus_base();
        let base_end = base.len();
        let config_tlv = tlv(b"\0CONFIG", br#"{"appName":"Demo"}"#);
        let mut canonical_updater = base.clone();
        let zero_layout = gen_index_header(0, 0, 0, 0, 0);
        canonical_updater[0x4E..0x4E + zero_layout.len()].copy_from_slice(&zero_layout);
        canonical_updater.extend_from_slice(&config_tlv);
        let installer_xxh = xxh_of(&canonical_updater);

        let metadata = RepoMetadata {
            repo_name: "Demo".into(),
            tag_name: "v1".into(),
            hashed: vec![],
            patches: vec![],
            installer: Some(InstallerInfo {
                size: canonical_updater.len() as u64,
                md5: None,
                xxh: Some(installer_xxh.clone()),
            }),
            deletes: vec![],
            packing_info: vec![],
            data_split_hint: None,
        };
        let meta_tlv = tlv(b"\0META", &serde_json::to_vec(&metadata).unwrap());

        let mut pkg = base;
        let layout = gen_index_header(
            base_end as u32,
            config_tlv.len() as u32,
            0,
            0,
            meta_tlv.len() as u32,
        );
        pkg[0x4E..0x4E + layout.len()].copy_from_slice(&layout);
        pkg.extend_from_slice(&config_tlv);
        pkg.extend_from_slice(&meta_tlv);
        crate::pack::test_pe::mock_sign_pe(&mut pkg, 0x1122_3344, 48);

        let pkg_path = dir.join("signed-v1.exe");
        std::fs::write(&pkg_path, &pkg).unwrap();

        let old = OldVersion::open(pkg_path.to_str().unwrap()).await.unwrap();
        let info = old.old_info("updater.exe", true).await.unwrap();
        assert_eq!(info.hash, installer_xxh);
        assert_eq!(info.size, canonical_updater.len() as u64);
        let bytes = old.old_bytes("updater.exe", true).await.unwrap();
        assert_eq!(bytes, canonical_updater);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn directory_old_version_normalizes_signed_updater() {
        let dir =
            std::env::temp_dir().join(format!("kachina-oldver-dirsign-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let mut unsigned_updater = crate::pack::test_pe::mock_pe32plus_base();
        let zero_layout = gen_index_header(0, 0, 0, 0, 0);
        unsigned_updater[0x4E..0x4E + zero_layout.len()].copy_from_slice(&zero_layout);
        unsigned_updater.extend_from_slice(&tlv(b"\0CONFIG", br#"{"appName":"Demo"}"#));
        let expected_xxh = xxh_of(&unsigned_updater);

        let mut signed_updater = unsigned_updater.clone();
        crate::pack::test_pe::mock_sign_pe(&mut signed_updater, 0x7788_99AA, 40);
        std::fs::write(dir.join("updater.exe"), &signed_updater).unwrap();

        let old = OldVersion::open(dir.to_str().unwrap()).await.unwrap();
        let info = old.old_info("updater.exe", true).await.unwrap();
        assert_eq!(info.hash, expected_xxh);
        assert_eq!(info.size, unsigned_updater.len() as u64);
        assert_eq!(
            old.old_bytes("updater.exe", true).await.unwrap(),
            unsigned_updater
        );
        // 普通文件（is_updater = false）原样返回，不被规范化
        assert_eq!(
            old.old_bytes("updater.exe", false).await.unwrap(),
            signed_updater
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
