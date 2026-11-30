use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::anyhow;
use serde_json::Value;

use crate::dfs::{
    create_dfs2_session, end_dfs2_session, get_dfs2_batch_chunk_urls, get_dfs2_metadata,
    get_http_with_range, solve_dfs2_challenge, Dfs2Data, Dfs2SessionInsights, Dfs2SessionStatus,
    InsightItem,
};
use crate::pack_format::{parse_index, parse_pack_layout, read_tlv, Embedded};
use crate::session::plan::HashKey;
use crate::session::plugin::{
    clean_plugin_url, forced_plugin_name, is_github_source, resolve_github_file_url,
};
use crate::session::ui::{PluginArgs, PluginHost, PluginResult};
use crate::utils::code::{
    attach_download_or, attach_metadata, is_retryable_network, Attach, Coded,
    MIRRORC_CONFIG_INVALID, NO_DOWNLOAD_NODE, PLUGIN_NOT_FOUND, PLUGIN_NO_UI, REMOTE_FILE_MISSING,
    SOURCE_INVALID, SOURCE_NEEDS_VERIFICATION,
};
use crate::utils::error::IntoAnyhow;
use crate::utils::metadata::{FileMeta, RepoMetadata};
use crate::API_CLIENT;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteKind {
    Direct,
    Dfs2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageKind {
    Packed,
    Hashed,
}

#[derive(Debug, Clone)]
pub enum ParsedSource {
    Http {
        remote: RemoteKind,
        storage: StorageKind,
        url: String,
    },
    Mirrorc {
        resource_id: String,
        channel: String,
        arch: Option<String>,
        os: Option<String>,
    },
    GitHub {
        raw: String,
        storage: StorageKind,
    },
    Plugin {
        name: String,
        raw: String,
    },
}

#[derive(Debug, Clone)]
pub struct FileLocation {
    pub url: Option<String>,
    pub offset: usize,
    pub size: usize,
    pub skip_decompress: bool,
    pub request_range: Option<String>,
}

fn range_key(offset: usize, size: usize) -> String {
    if size == 0 {
        format!("{offset}-")
    } else {
        format!("{}-{}", offset, offset + size - 1)
    }
}

impl FileLocation {
    fn remote(
        url: String,
        offset: usize,
        size: usize,
        skip_decompress: bool,
        request_range: Option<String>,
    ) -> Self {
        Self {
            url: Some(url),
            offset,
            size,
            skip_decompress,
            request_range: Some(request_range.unwrap_or_else(|| range_key(offset, size))),
        }
    }
}

#[derive(Debug, Clone)]
struct Dfs2Session {
    api_url: String,
    session_id: String,
    base_url: String,
    res_id: String,
}

/// A logical range of the virtual package mapped onto `path` (relative to the
/// metadata document's directory) at `phys_offset`.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Extent {
    pub offset: u64,
    pub len: u64,
    #[serde(default)]
    pub phys_offset: u64,
    pub path: String,
}

#[derive(Default)]
pub struct SourceCtx {
    pub parsed: Option<ParsedSource>,
    pub index: HashMap<String, Embedded>,
    pub installer_end: usize,
    pub resource_version: Option<String>,
    pub policy: super::download_plan::Policy,
    /// `data_split_hint` shifted into absolute package coordinates by
    /// `data_end`; `None` lets the planner merge freely.
    pub merge_windows: Option<Vec<(u64, u64)>>,
    /// Static extent map served without a scheduler: logical ranges resolve
    /// into `{extent_base}/{path}#range=...` instead of the package URL.
    pub extents: Option<Vec<Extent>>,
    pub extent_base: String,
    /// The session installs the package's own metadata: see
    /// [`restore_local_package`](Self::restore_local_package).
    local_package: bool,
    dfs2: Option<Dfs2Session>,
    plugin_session: bool,
    plugin: Option<Arc<dyn PluginHost>>,
    insights: Arc<Mutex<Vec<InsightItem>>>,
}

impl SourceCtx {
    /// DFS2 session id once a session exists; hung on session errors as `DfsSession`.
    pub fn dfs2_session_id(&self) -> Option<String> {
        self.dfs2.as_ref().map(|s| s.session_id.clone())
    }

    pub fn has_dfs2_session(&self) -> bool {
        self.dfs2.is_some()
    }

    pub fn from_embedded(files: &[Embedded]) -> Self {
        let mut index = HashMap::new();
        for file in files {
            index.insert(file.name.clone(), file.clone());
        }
        Self {
            parsed: None,
            index,
            installer_end: 0,
            resource_version: None,
            policy: super::download_plan::Policy::default(),
            merge_windows: None,
            extents: None,
            extent_base: String::new(),
            local_package: false,
            dfs2: None,
            plugin_session: false,
            plugin: None,
            insights: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn attach_plugin(&mut self, host: Option<Arc<dyn PluginHost>>) {
        self.plugin = host;
    }

    pub fn find(&self, name: &str) -> Option<&Embedded> {
        self.index.get(name)
    }

    pub fn insight_sink(&self) -> Arc<Mutex<Vec<InsightItem>>> {
        self.insights.clone()
    }

    pub fn add_insight(&self, mut item: InsightItem, mode: Option<&str>) {
        if let Some(mode) = mode {
            item.mode = Some(mode.to_string());
        }
        if let Ok(mut items) = self.insights.lock() {
            items.push(item);
        }
    }

    pub fn insight_snapshot(&self) -> Vec<InsightItem> {
        self.insights
            .lock()
            .map(|items| items.clone())
            .unwrap_or_default()
    }

    /// 切源或回退本地安装前清掉远端布局状态：extents/merge_windows 属于
    /// 上一个元数据来源，残留会让 resolve_install_source 误判走 Sliced。
    fn reset_remote_layout(&mut self) {
        self.extents = None;
        self.extent_base.clear();
        self.merge_windows = None;
    }

    /// The session installs the package's own metadata: the index is the
    /// package's, and its files are read from the package only.
    pub fn restore_local_package(
        &mut self,
        embedded_index: Option<&[Embedded]>,
        resource_version: Option<String>,
    ) {
        self.local_package = true;
        self.reset_remote_layout();
        self.index.clear();
        if let Some(index) = embedded_index {
            for file in index {
                self.index.insert(file.name.clone(), file.clone());
            }
            self.installer_end = index.iter().map(|file| file.offset).min().unwrap_or(0);
        } else {
            self.installer_end = 0;
        }
        self.resource_version = resource_version;
    }

    pub fn local_package(&self) -> bool {
        self.local_package
    }

    /// Whether a range of the package can get a URL: a DFS2 source has URLs
    /// only within its session.
    pub fn serves_ranges(&self) -> bool {
        !matches!(
            self.parsed,
            Some(ParsedSource::Http {
                remote: RemoteKind::Dfs2,
                ..
            })
        ) || self.dfs2.is_some()
    }
}

pub fn parse_source(source: &str) -> anyhow::Result<ParsedSource> {
    if source.starts_with("mirrorc://") {
        let url = url::Url::parse(source)
            .map_err(|e| anyhow::Error::from(e).attach_with(MIRRORC_CONFIG_INVALID, source))?;
        let resource_id = url.host_str().unwrap_or_default().to_string();
        if resource_id.is_empty() {
            return Err(anyhow::Error::from(Coded::bare_with(
                MIRRORC_CONFIG_INVALID,
                source,
            )));
        }
        let params = url.query_pairs();
        let mut channel = "stable".to_string();
        let mut arch = None;
        let mut os = None;
        for (k, v) in params {
            match k.as_ref() {
                "channel" => channel = v.into_owned(),
                "arch" => arch = Some(v.into_owned()),
                "os" => os = Some(v.into_owned()),
                _ => {}
            }
        }
        return Ok(ParsedSource::Mirrorc {
            resource_id,
            channel,
            arch,
            os,
        });
    }

    let forced_github = forced_plugin_name(source).as_deref() == Some("github");
    if let Some(name) = forced_plugin_name(source) {
        if name != "github" && !is_github_source(source) {
            return Ok(ParsedSource::Plugin {
                name,
                raw: source.to_string(),
            });
        }
    }

    let rest = source;
    let (remote, rest) = if let Some(r) = rest.strip_prefix("dfs2+") {
        (RemoteKind::Dfs2, r)
    } else if rest.starts_with("dfs+") {
        return Err(anyhow!("dfs1 sources are no longer supported: {source}")
            .attach(SOURCE_INVALID));
    } else {
        (RemoteKind::Direct, rest)
    };
    let (storage_hint, rest) = if let Some(r) = rest.strip_prefix("hashed+") {
        (Some(StorageKind::Hashed), r)
    } else if let Some(r) = rest.strip_prefix("packed+") {
        (Some(StorageKind::Packed), r)
    } else if let Some(r) = rest.strip_prefix("auto+") {
        (None, r)
    } else {
        (None, rest)
    };
    let rest = if rest.contains("plugin-") {
        clean_plugin_url(rest)
    } else {
        rest.to_string()
    };
    if !rest.starts_with("http://") && !rest.starts_with("https://") {
        return Err(anyhow!("Invalid dfs source: {source}").attach(SOURCE_INVALID));
    }
    let storage = if let Some(s) = storage_hint {
        s
    } else {
        let url = url::Url::parse(&rest)
            .map_err(|_| anyhow!("Invalid dfs source: {source}").attach(SOURCE_INVALID))?;
        if url.path().ends_with(".exe") {
            StorageKind::Packed
        } else if url.path().ends_with(".json") {
            StorageKind::Hashed
        } else {
            return Err(anyhow!("Invalid dfs source: {source}").attach(SOURCE_INVALID));
        }
    };
    if forced_github || is_github_source(source) || is_github_source(&rest) {
        return Ok(ParsedSource::GitHub {
            raw: source.to_string(),
            storage,
        });
    }
    Ok(ParsedSource::Http {
        remote,
        storage,
        url: rest,
    })
}

pub fn needs_js_plugin(source: &str) -> bool {
    matches!(parse_source(source), Ok(ParsedSource::Plugin { .. }))
}

async fn fetch_hashed_metadata(url: &str, ctx: &mut SourceCtx) -> anyhow::Result<RepoMetadata> {
    let res = API_CLIENT
        .get(url)
        .send()
        .await
        .map_err(|e| attach_metadata(e.into()))?;
    if !res.status().is_success() {
        let status = res.status().as_u16();
        let body = res.text().await.unwrap_or_default();
        return Err(attach_metadata(anyhow::Error::new(
            crate::dfs::HttpStatus::new(status, body),
        )));
    }
    // extent paths are relative to the document that was actually served;
    // a redirect must not leave them anchored to the original URL.
    let final_url = res.url().to_string();
    let body = res.text().await.map_err(|e| attach_metadata(e.into()))?;
    let doc: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| attach_metadata(e.into()))?;
    // A split artifact (`{ver}.json`) is the dfs2 `data` payload on disk:
    // `index`/`metadata`/`installer_end` populate the context, `size`/`extents`
    // give the logical -> physical map the download side derives URLs from.
    // A bare RepoMetadata document is the hashed layout.
    if doc.get("extents").is_some() {
        return apply_extent_doc(&doc, &final_url, ctx).await;
    }
    serde_json::from_value(doc).map_err(|e| attach_metadata(e.into()))
}

/// `{base}/{path}#range=phys-phys` for a logical range covered by one extent,
/// `#range=0-` when it is the whole extent.
fn extent_url(extents: &[Extent], base: &str, start: u64, size: u64) -> anyhow::Result<String> {
    // size 为 0 时 phys+size-1 下溢，且零长请求本来就没有可拉的字节
    if size == 0 {
        return Err(anyhow!("empty range at {start}").attach(crate::utils::code::METADATA_INVALID));
    }
    let end = start
        .checked_add(size)
        .ok_or_else(|| anyhow!("range {start}+{size} overflows").attach(crate::utils::code::METADATA_INVALID))?;
    let extent = extents
        .iter()
        .find(|e| e.offset <= start && end <= e.offset + e.len)
        .ok_or_else(|| {
            anyhow!("no extent covers range {start}-{end}")
                .attach(crate::utils::code::METADATA_INVALID)
        })?;
    let phys = extent.phys_offset + start - extent.offset;
    // `#range=0-` 只在请求恰好覆盖整个物理文件时使用：起点为 0、长度等满，
    // 且没有别的 extent 引用同一路径的更后段（多段共用一个物理文件时
    // 不能按整文件签名，否则会把后续段也拉回来）。
    let whole_file = phys == 0
        && size == extent.len
        && !extents
            .iter()
            .any(|o| o.path == extent.path && o.phys_offset + o.len > phys + size);
    let fragment = if whole_file {
        "#range=0-".to_string()
    } else {
        format!("#range={phys}-{}", phys + size - 1)
    };
    Ok(format!("{base}/{}{fragment}", extent.path))
}

async fn apply_extent_doc(
    doc: &serde_json::Value,
    url: &str,
    ctx: &mut SourceCtx,
) -> anyhow::Result<RepoMetadata> {
    ctx.reset_remote_layout();
    let mut extents: Vec<Extent> = serde_json::from_value(doc["extents"].clone())
        .map_err(|e| attach_metadata(e.into()))?;
    // 逻辑结束位置溢出的 extent 会在窗口派生与 URL 拼接里 panic，入库前先拒绝
    for e in &extents {
        if e.offset.checked_add(e.len).is_none() {
            return Err(anyhow!("extent at {} with len {} overflows", e.offset, e.len)
                .attach(crate::utils::code::METADATA_INVALID));
        }
    }
    extents.sort_by_key(|e| e.offset);
    ctx.extents = Some(extents);
    let url_path = url.split(['?', '#']).next().unwrap_or(url);
    ctx.extent_base = url_path
        .rsplit_once('/')
        .map(|(dir, _)| dir.to_string())
        .unwrap_or_default();
    // 仅 extents 的文档是一个虚拟整包：头部与索引区都落在 extent 0，
    // 用 extent 映射虚拉回这些字节，走整包索引路径补齐 index/metadata。
    if !(doc.get("index").is_some() && doc.get("metadata").is_some()) {
        let (extents, base) = (
            ctx.extents.clone().unwrap_or_default(),
            ctx.extent_base.clone(),
        );
        let fetch = |off: u64, len: u64| -> anyhow::Result<_> {
            let url = extent_url(&extents, &base, off, len)?;
            Ok(get_http_with_range(url, off, len))
        };
        let (_status, pre) = fetch(0, 256)?.await.into_anyhow()?;
        let layout = parse_pack_layout(&pre).ok_or_else(|| {
            anyhow!("invalid remote index header").attach(crate::utils::code::METADATA_INVALID)
        })?;
        let index_start = layout.base_end as u64;
        let data_end = index_start
            + layout.config_len as u64
            + layout.theme_len as u64
            + layout.index_len as u64
            + layout.manifest_len as u64;
        let (_status, index_data) = fetch(index_start, data_end - index_start)?
            .await
            .into_anyhow()?;
        let metadata = apply_packed_index(&index_data, index_start, &layout, ctx)?;
        derive_windows_from_extents(ctx);
        return Ok(metadata);
    }
    let index = doc["index"].as_object().ok_or_else(|| {
        anyhow!("extent document has no index object").attach(crate::utils::code::METADATA_INVALID)
    })?;
    ctx.index.clear();
    let mut data_end = None;
    for (key, info) in index {
        let name = info["name"].as_str().unwrap_or_default().to_string();
        let offset = info["offset"].as_u64().unwrap_or_default() as usize;
        let size = info["size"].as_u64().unwrap_or_default() as usize;
        if name == "\0META" {
            data_end = Some(offset + size);
        }
        ctx.index.insert(
            key.clone(),
            Embedded {
                name,
                offset,
                raw_offset: info["raw_offset"].as_u64().unwrap_or_default() as usize,
                size,
            },
        );
    }
    ctx.installer_end = doc["installer_end"].as_u64().unwrap_or_default() as usize;
    let metadata: RepoMetadata = serde_json::from_value(doc["metadata"].clone())
        .map_err(|e| attach_metadata(e.into()))?;
    if let (Some(hint), Some(data_end)) = (metadata.data_split_hint.clone(), data_end) {
        ctx.merge_windows = Some(crate::session::download_plan::windows(
            &hint,
            data_end as u64,
        ));
    }
    derive_windows_from_extents(ctx);
    tracing::info!(
        "extents={:?} data_end={:?} windows={:?}",
        ctx.extents.as_ref().map(|e| e.len()),
        data_end,
        ctx.merge_windows
    );
    Ok(metadata)
}

/// 无 `data_split_hint` 的多 extent 文档：按 extent 逻辑区间派生合并窗口，
/// 防止规划器跨 extent 合并出一个任何单 extent 都覆盖不了的区间。
/// extent 已是绝对逻辑坐标，`windows(..., 0)` 只做排序与重叠合并，
/// 相邻 extent 边界保留为不可合并线。
fn derive_windows_from_extents(ctx: &mut SourceCtx) {
    if ctx.merge_windows.is_some() {
        return;
    }
    if let Some(extents) = ctx.extents.as_ref() {
        let hint: Vec<(u64, u64)> = extents
            .iter()
            .map(|e| (e.offset, e.offset + e.len))
            .collect();
        ctx.merge_windows = Some(crate::session::download_plan::windows(&hint, 0));
    }
}

async fn fetch_dfs2_metadata(api_url: &str, ctx: &mut SourceCtx) -> anyhow::Result<RepoMetadata> {
    ctx.reset_remote_layout();
    let (dfs2, policy) = get_dfs2_metadata(api_url.to_string())
        .await
        .map_err(attach_metadata)?;
    ctx.policy = policy;
    let data = dfs2.data.ok_or_else(|| {
        anyhow!("dfs2 metadata is null").attach(crate::utils::code::METADATA_INVALID)
    })?;
    ctx.index.clear();
    let mut data_end = None;
    for (name, info) in data.index {
        if info.name == "\0META" {
            data_end = Some(info.offset + info.size);
        }
        ctx.index.insert(
            name,
            Embedded {
                name: info.name,
                offset: info.offset as usize,
                raw_offset: info.raw_offset as usize,
                size: info.size as usize,
            },
        );
    }
    ctx.installer_end = data.installer_end as usize;
    ctx.resource_version = Some(dfs2.resource_version);
    // `data_end` is the end of the `\0META` index entry; the hint's windows
    // are relative to it. A hint without a recoverable `data_end` is dropped:
    // an unsignable merge then falls back to whole files instead.
    if let Some(hint) = data.metadata.data_split_hint.clone() {
        if let Some(data_end) = data_end {
            ctx.merge_windows = Some(crate::session::download_plan::windows(
                &hint,
                u64::from(data_end),
            ));
        }
    }
    tracing::info!(
        "dfs2 hint={:?} data_end={:?} windows={:?}",
        data.metadata.data_split_hint,
        data_end,
        ctx.merge_windows
    );
    Ok(data.metadata)
}

async fn refresh_packed_index(apiurl: &str, ctx: &mut SourceCtx) -> anyhow::Result<RepoMetadata> {
    // reset 在这里而非 apply_packed_index：apply_extent_doc 会先填好 extents
    // 再调 apply_packed_index，在那里清会把刚填的抹掉。
    ctx.reset_remote_layout();
    let (_status, pre) = get_http_with_range(apiurl.to_string(), 0, 256)
        .await
        .into_anyhow()?;
    let layout = parse_pack_layout(&pre).ok_or_else(|| {
        anyhow!("invalid remote index header").attach(crate::utils::code::METADATA_INVALID)
    })?;
    let index_start = layout.base_end as u64;
    let data_end = index_start
        + layout.config_len as u64
        + layout.theme_len as u64
        + layout.index_len as u64
        + layout.manifest_len as u64;
    let (_status, index_data) =
        get_http_with_range(apiurl.to_string(), index_start, data_end - index_start)
            .await
            .into_anyhow()?;
    apply_packed_index(&index_data, index_start, &layout, ctx)
}

/// Parse the `\\0CONFIG\\0IMAGE\\0INDEX\\0META` block fetched from `index_start`
/// and populate `ctx` with index, installer_end and merge windows.
fn apply_packed_index(
    index_data: &[u8],
    index_start: u64,
    layout: &crate::pack_format::PackLayout,
    ctx: &mut SourceCtx,
) -> anyhow::Result<RepoMetadata> {
    let config_sz = layout.config_len as u64;
    let theme_sz = layout.theme_len as u64;
    let data_end = index_start
        + layout.index_len as u64
        + config_sz
        + theme_sz
        + layout.manifest_len as u64;
    // 取回的是 \0CONFIG、\0IMAGE、\0INDEX、\0META 首尾相接的一段
    let mut metadata = None;
    let mut pos = 0;
    while let Some(entry) = read_tlv(&index_data, pos) {
        pos = entry.offset + entry.size;
        let data = &index_data[entry.offset..pos];
        match entry.name.as_str() {
            "\0META" => {
                // 走 from_str：RepoMetadata 的反序列化按 Deserializer 类型单态化，
                // 只用 StrRead 一种可省掉整棵 SliceRead 副本。
                let text = std::str::from_utf8(data).map_err(|e| attach_metadata(e.into()))?;
                metadata = Some(
                    serde_json::from_str::<RepoMetadata>(text)
                        .map_err(|e| attach_metadata(e.into()))?,
                );
            }
            "\0INDEX" => {
                let index = parse_index(data, index_start as usize).ok_or_else(|| {
                    anyhow!("malformed remote index").attach(crate::utils::code::METADATA_INVALID)
                })?;
                for file in index {
                    ctx.index.insert(file.name.clone(), file);
                }
            }
            _ => {}
        }
    }
    ctx.installer_end = (index_start + config_sz + theme_sz) as usize;
    let metadata = metadata.ok_or_else(|| {
        anyhow!("packed index has no metadata").attach(crate::utils::code::METADATA_INVALID)
    })?;
    ctx.merge_windows = metadata
        .data_split_hint
        .clone()
        .map(|hint| crate::session::download_plan::windows(&hint, data_end));
    Ok(metadata)
}

pub async fn fetch_metadata(source: &str, ctx: &mut SourceCtx) -> anyhow::Result<RepoMetadata> {
    let parsed = parse_source(source)?;
    ctx.parsed = Some(parsed.clone());
    match parsed {
        ParsedSource::Plugin { name, raw } => fetch_plugin_metadata(&name, &raw, ctx).await,
        ParsedSource::Mirrorc { .. } => Err(anyhow!("mirrorc metadata is handled separately")
            .attach(crate::utils::code::SOURCE_INVALID)),
        ParsedSource::GitHub { raw, storage } => match storage {
            StorageKind::Hashed => {
                let url = resolve_github_file_url(&raw).await?;
                fetch_hashed_metadata(&url, ctx).await
            }
            StorageKind::Packed => {
                let url = resolve_github_file_url(&raw).await?;
                refresh_packed_index(&url, ctx).await
            }
        },
        ParsedSource::Http {
            remote,
            storage,
            url,
        } => match remote {
            RemoteKind::Dfs2 => fetch_dfs2_metadata(&url, ctx).await,
            RemoteKind::Direct => match storage {
                StorageKind::Hashed => fetch_hashed_metadata(&url, ctx).await,
                StorageKind::Packed => refresh_packed_index(&url, ctx).await,
            },
        },
    }
}

pub async fn resolve_file_location(
    ctx: &SourceCtx,
    hash: &str,
    installer: bool,
) -> anyhow::Result<FileLocation> {
    let Some(parsed) = ctx.parsed.as_ref() else {
        return Err(anyhow!("source not loaded").attach(crate::utils::code::SOURCE_INVALID));
    };
    // extent 布局下文件只能经 Sliced 从虚拟包切出；走到这里说明不在索引里
    // （installer 首段非零时已在 resolve_install_source 走 Sliced），不能像
    // hashed 布局一样拼 `{dir}/hashed/{hash}` 凑出并不存在的地址。
    if ctx.extents.is_some() {
        return Err(anyhow!("no file in remote binary").attach(REMOTE_FILE_MISSING));
    }
    match parsed {
        ParsedSource::Plugin { name, raw } => {
            resolve_plugin_location(ctx, name, raw, hash, installer).await
        }
        ParsedSource::Mirrorc { .. } => Err(anyhow!("mirrorc does not resolve hashed files")
            .attach(crate::utils::code::SOURCE_INVALID)),
        ParsedSource::GitHub { raw, storage } => {
            let file_url = resolve_github_file_url(raw).await?;
            match storage {
                StorageKind::Hashed => Ok(FileLocation::remote(
                    hashed_file_url(&file_url, hash),
                    0,
                    0,
                    false,
                    Some("0-".to_string()),
                )),
                StorageKind::Packed => {
                    if let Some(file) = ctx.find(hash) {
                        Ok(FileLocation::remote(
                            file_url,
                            file.offset,
                            file.size,
                            false,
                            None,
                        ))
                    } else if installer {
                        Ok(FileLocation::remote(
                            file_url,
                            0,
                            ctx.installer_end,
                            true,
                            None,
                        ))
                    } else {
                        Err(anyhow!("no file in remote binary").attach(REMOTE_FILE_MISSING))
                    }
                }
            }
        }
        ParsedSource::Http {
            remote,
            storage,
            url,
        } => match remote {
            // Index entries and the installer prefix become `Sliced` sources that
            // the executor resolves once it holds a request slot.
            RemoteKind::Dfs2 => Err(anyhow!("no file in dfs2 index").attach(REMOTE_FILE_MISSING)),
            RemoteKind::Direct => match storage {
                StorageKind::Hashed => Ok(FileLocation::remote(
                    hashed_file_url(url, hash),
                    0,
                    0,
                    false,
                    Some("0-".to_string()),
                )),
                StorageKind::Packed => {
                    if let Some(file) = ctx.find(hash) {
                        Ok(FileLocation::remote(
                            url.clone(),
                            file.offset,
                            file.size,
                            false,
                            None,
                        ))
                    } else if installer {
                        Ok(FileLocation::remote(
                            url.clone(),
                            0,
                            ctx.installer_end,
                            true,
                            None,
                        ))
                    } else {
                        Err(anyhow!("no file in remote binary").attach(REMOTE_FILE_MISSING))
                    }
                }
            },
        },
    }
}

/// Resolves one window of range requests, one result per input range. DFS2
/// asks the session API for all distinct ranges in one batch request: a range
/// the answer leaves without a URL fails alone, a failed batch fails every
/// range. Other sources resolve each range on its own.
pub async fn resolve_range_urls(
    ctx: &SourceCtx,
    ranges: &[(u64, u64)],
) -> Vec<Result<String, String>> {
    let session = match (&ctx.parsed, &ctx.dfs2) {
        (
            Some(ParsedSource::Http {
                remote: RemoteKind::Dfs2,
                ..
            }),
            Some(session),
        ) => session,
        _ => {
            return futures::future::join_all(ranges.iter().map(|&(start, len)| async move {
                resolve_range_url(ctx, start as usize, len as usize)
                    .await
                    .map_err(|err| format!("{err:#}"))
            }))
            .await
        }
    };
    let keys: Vec<String> = ranges
        .iter()
        .map(|&(start, len)| format!("{start}-{}", start + len.saturating_sub(1)))
        .collect();
    let mut distinct = keys.clone();
    distinct.sort();
    distinct.dedup();
    let session_api = format!(
        "{}/session/{}/{}",
        session.base_url, session.session_id, session.res_id
    );
    match get_dfs2_batch_chunk_urls(session_api, distinct).await {
        Ok(resp) => keys
            .iter()
            .map(|key| {
                let entry = resp.urls.get(key);
                entry.and_then(|e| e.url.clone()).ok_or_else(|| {
                    entry
                        .and_then(|e| e.error.clone())
                        .unwrap_or_else(|| format!("no url for range {key}"))
                })
            })
            .collect(),
        Err(err) => {
            let err = format!(
                "{:#}",
                attach_download_or(err, NO_DOWNLOAD_NODE, None, None)
            );
            keys.iter().map(|_| Err(err.clone())).collect()
        }
    }
}

async fn resolve_range_url(
    ctx: &SourceCtx,
    start: usize,
    size: usize,
) -> anyhow::Result<String> {
    // 无调度器的静态映射优先于源形态：逻辑区间落到单个 extent 内才有 URL，
    // 跨 extent 或落入间隙由规划保证不发生，这里兜底报错。
    if let Some(extents) = ctx.extents.as_ref() {
        return extent_url(extents, &ctx.extent_base, start as u64, size as u64);
    }
    let Some(parsed) = ctx.parsed.as_ref() else {
        return Err(anyhow!("source not loaded").attach(crate::utils::code::SOURCE_INVALID));
    };
    match parsed {
        ParsedSource::Plugin { name, raw } => {
            let end = start + size.saturating_sub(1);
            plugin_chunk_url(ctx, name, raw, &format!("{start}-{end}")).await
        }
        ParsedSource::Mirrorc { .. } => {
            Err(anyhow!("mirrorc has no range url").attach(crate::utils::code::SOURCE_INVALID))
        }
        ParsedSource::GitHub { raw, .. } => resolve_github_file_url(raw).await,
        ParsedSource::Http { remote, url, .. } => match remote {
            RemoteKind::Direct => Ok(url.clone()),
            RemoteKind::Dfs2 => Err(anyhow!("DFS2 session not found").attach(NO_DOWNLOAD_NODE)),
        },
    }
}

pub async fn ensure_dfs2_session(
    ctx: &mut SourceCtx,
    ranges: Vec<String>,
    extras: Option<&str>,
) -> anyhow::Result<()> {
    if let Some(ParsedSource::Plugin { name, raw }) = ctx.parsed.clone() {
        return ensure_plugin_session(ctx, &name, &raw, ranges).await;
    }
    let Some(ParsedSource::Http {
        remote: RemoteKind::Dfs2,
        url,
        ..
    }) = ctx.parsed.clone()
    else {
        return Ok(());
    };
    if ranges.is_empty() {
        return Ok(());
    }
    let extras_obj =
        extras.filter(|s| !s.trim().is_empty()).and_then(|s| {
            match serde_json::from_str::<Value>(s) {
                Ok(value) => Some(value),
                Err(err) => {
                    tracing::warn!("dfs extras is not JSON, ignore: {err}");
                    None
                }
            }
        });
    let sid = match create_dfs2_session_with_challenge(
        url.clone(),
        Some(ranges),
        ctx.resource_version.clone(),
        extras_obj,
    )
    .await
    {
        Ok(sid) => sid,
        Err(err) => {
            tracing::error!("Failed to create DFS2 session: {err:#}");
            return Err(err);
        }
    };
    let parsed =
        url::Url::parse(&url).map_err(|e| anyhow::Error::from(e).attach(NO_DOWNLOAD_NODE))?;
    let mut authority = parsed.host_str().unwrap_or("").to_string();
    if let Some(port) = parsed.port() {
        authority.push_str(&format!(":{port}"));
    }
    let base_url = format!("{}://{authority}", parsed.scheme());
    let res_id = parsed
        .path_segments()
        .and_then(|mut s| s.next_back())
        .unwrap_or("")
        .to_string();
    ctx.dfs2 = Some(Dfs2Session {
        api_url: url,
        session_id: sid.clone(),
        base_url,
        res_id,
    });
    tracing::info!("DFS2 session created successfully: {sid}");
    Ok(())
}

fn is_network_err(err: &anyhow::Error) -> bool {
    is_retryable_network(err)
}

async fn create_dfs2_session_with_challenge(
    api_url: String,
    chunks: Option<Vec<String>>,
    version: Option<String>,
    extras: Option<Value>,
) -> anyhow::Result<String> {
    let delays = [200u64, 600, 1000];
    let mut last_err = None;
    for (i, delay) in delays.iter().enumerate() {
        match create_dfs2_session_once(
            api_url.clone(),
            chunks.clone(),
            version.clone(),
            extras.clone(),
        )
        .await
        {
            Ok(sid) => return Ok(sid),
            Err(err) => {
                if is_network_err(&err) && i + 1 < delays.len() {
                    tracing::warn!("dfs2 session network error, retry in {delay}ms: {err:#}");
                    tokio::time::sleep(Duration::from_millis(*delay)).await;
                    last_err = Some(err);
                    continue;
                }
                return Err(attach_download_or(err, NO_DOWNLOAD_NODE, None, None));
            }
        }
    }
    Err(last_err
        .map(|e| attach_download_or(e, NO_DOWNLOAD_NODE, None, None))
        .unwrap_or_else(|| anyhow::Error::from(Coded::bare(NO_DOWNLOAD_NODE))))
}

async fn create_dfs2_session_once(
    api_url: String,
    chunks: Option<Vec<String>>,
    version: Option<String>,
    extras: Option<Value>,
) -> anyhow::Result<String> {
    let mut challenge_response = None;
    let mut session_id = None;
    for _ in 0..3 {
        let resp = create_dfs2_session(
            api_url.clone(),
            chunks.clone(),
            version.clone(),
            challenge_response.clone(),
            session_id.clone(),
            extras.clone(),
        )
        .await?;
        if let Some(sid) = resp.sid.clone() {
            if resp.challenge.is_none() {
                return Ok(sid);
            }
        }
        if let (Some(challenge), Some(data), Some(sid)) = (resp.challenge, resp.data, resp.sid) {
            if challenge == "web" {
                let _ = data;
                return Err(anyhow::Error::from(Coded::bare(SOURCE_NEEDS_VERIFICATION)));
            }
            challenge_response = Some(
                solve_dfs2_challenge(challenge, data)
                    .await
                    .map_err(|e| anyhow!(e).attach(NO_DOWNLOAD_NODE))?,
            );
            session_id = Some(sid);
            continue;
        }
        return Err(anyhow!("invalid session response format").attach(NO_DOWNLOAD_NODE));
    }
    Err(anyhow!("failed to create session after 3 challenge attempts").attach(NO_DOWNLOAD_NODE))
}

pub async fn cleanup_dfs2(ctx: &mut SourceCtx, status: Dfs2SessionStatus) {
    let insights = ctx.insight_snapshot();
    let payload = if insights.is_empty() {
        None
    } else {
        Some(Dfs2SessionInsights {
            servers: insights.clone(),
        })
    };
    if let Some(session) = ctx.dfs2.take() {
        tracing::info!("Ending DFS2 session: {} ({status:?})", session.session_id);
        let session_api = format!(
            "{}/session/{}/{}",
            session.base_url, session.session_id, session.res_id
        );
        let started = std::time::Instant::now();
        if let Err(err) = end_dfs2_session(session_api, payload, Some(status)).await {
            tracing::warn!(
                "end dfs2 session failed after {:?}: {err}",
                started.elapsed()
            );
        } else {
            tracing::info!(
                "DFS2 session ended successfully after {:?}: {}",
                started.elapsed(),
                session.session_id
            );
        }
        let _ = session.api_url;
    }
    if ctx.plugin_session {
        ctx.plugin_session = false;
        if let Some(ParsedSource::Plugin { name, raw }) = ctx.parsed.clone() {
            let insights = if insights.is_empty() {
                None
            } else {
                Some(serde_json::json!({ "servers": insights }))
            };
            let end = plugin_call(
                ctx,
                PluginArgs {
                    method: "endSession".to_string(),
                    name,
                    url: clean_plugin_url(&raw),
                    range: None,
                    diffchunks: None,
                    insights,
                },
            );
            match tokio::time::timeout(crate::dfs::END_SESSION_TIMEOUT, end).await {
                Ok(Ok(PluginResult::Unimplemented)) | Ok(Ok(PluginResult::Value(_))) => {}
                Ok(Err(err)) => tracing::warn!("plugin endSession failed: {err}"),
                Err(_) => tracing::warn!(
                    "plugin endSession gave no answer within {:?}",
                    crate::dfs::END_SESSION_TIMEOUT
                ),
            }
        }
    }
}

async fn fetch_plugin_metadata(
    name: &str,
    raw: &str,
    ctx: &mut SourceCtx,
) -> anyhow::Result<RepoMetadata> {
    let clean = clean_plugin_url(raw);
    match plugin_call(
        ctx,
        PluginArgs {
            method: "getMetadata".to_string(),
            name: name.to_string(),
            url: clean.clone(),
            range: None,
            diffchunks: None,
            insights: None,
        },
    )
    .await?
    {
        PluginResult::Value(data) if data != "null" && !data.is_empty() => {
            apply_plugin_metadata(ctx, data)
        }
        PluginResult::Unimplemented | PluginResult::Value(_) => {
            let url = plugin_chunk_url(ctx, name, raw, "").await?;
            refresh_packed_index(&url, ctx).await
        }
    }
}

fn apply_plugin_metadata(ctx: &mut SourceCtx, data: String) -> anyhow::Result<RepoMetadata> {
    ctx.reset_remote_layout();
    let data: Dfs2Data = serde_json::from_str(&data).map_err(|e| attach_metadata(e.into()))?;
    ctx.index.clear();
    let mut data_end = None;
    for (name, info) in data.index {
        if info.name == "\0META" {
            data_end = Some(info.offset + info.size);
        }
        ctx.index.insert(
            name,
            Embedded {
                name: info.name,
                offset: info.offset as usize,
                raw_offset: info.raw_offset as usize,
                size: info.size as usize,
            },
        );
    }
    ctx.installer_end = data.installer_end as usize;
    if let (Some(hint), Some(data_end)) = (data.metadata.data_split_hint.clone(), data_end) {
        ctx.merge_windows = Some(crate::session::download_plan::windows(
            &hint,
            u64::from(data_end),
        ));
    }
    Ok(data.metadata)
}

async fn resolve_plugin_location(
    ctx: &SourceCtx,
    name: &str,
    raw: &str,
    hash: &str,
    installer: bool,
) -> anyhow::Result<FileLocation> {
    if let Some(file) = ctx.find(hash) {
        let end = file.offset + file.size.saturating_sub(1);
        let range = format!("{}-{end}", file.offset);
        let url = plugin_chunk_url(ctx, name, raw, &range).await?;
        Ok(FileLocation::remote(
            url,
            file.offset,
            file.size,
            false,
            Some(range),
        ))
    } else if installer {
        let end = ctx.installer_end.max(1);
        let range = format!("0-{}", end - 1);
        let url = plugin_chunk_url(ctx, name, raw, &range).await?;
        Ok(FileLocation::remote(
            url,
            0,
            ctx.installer_end,
            true,
            Some(range),
        ))
    } else {
        Err(anyhow!("no file in remote binary").attach(REMOTE_FILE_MISSING))
    }
}

async fn ensure_plugin_session(
    ctx: &mut SourceCtx,
    name: &str,
    raw: &str,
    ranges: Vec<String>,
) -> anyhow::Result<()> {
    if ranges.is_empty() || ctx.plugin_session {
        return Ok(());
    }
    match plugin_call(
        ctx,
        PluginArgs {
            method: "createSession".to_string(),
            name: name.to_string(),
            url: clean_plugin_url(raw),
            range: None,
            diffchunks: Some(ranges),
            insights: None,
        },
    )
    .await
    {
        Ok(PluginResult::Unimplemented) => {
            tracing::info!("Plugin session unimplemented, skip createSession");
            Ok(())
        }
        Ok(PluginResult::Value(data)) => {
            ctx.plugin_session = true;
            tracing::info!("Plugin session created: {data}");
            Ok(())
        }
        Err(err) => {
            tracing::error!("Failed to create plugin session: {err}");
            Err(attach_download_or(err, NO_DOWNLOAD_NODE, None, None))
        }
    }
}

#[derive(serde::Deserialize)]
struct PluginChunkUrl {
    url: String,
}

async fn plugin_chunk_url(
    ctx: &SourceCtx,
    name: &str,
    raw: &str,
    range: &str,
) -> anyhow::Result<String> {
    match plugin_call(
        ctx,
        PluginArgs {
            method: "getChunkUrl".to_string(),
            name: name.to_string(),
            url: clean_plugin_url(raw),
            range: Some(range.to_string()),
            diffchunks: None,
            insights: None,
        },
    )
    .await?
    {
        PluginResult::Unimplemented => Err(anyhow::Error::from(Coded::bare_with(
            PLUGIN_NOT_FOUND,
            name,
        ))),
        PluginResult::Value(data) => serde_json::from_str::<PluginChunkUrl>(&data)
            .ok()
            .map(|c| c.url)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("plugin getChunkUrl returned no url").attach(NO_DOWNLOAD_NODE)),
    }
}

async fn plugin_call(ctx: &SourceCtx, args: PluginArgs) -> anyhow::Result<PluginResult> {
    let Some(host) = ctx.plugin.as_ref() else {
        return Err(anyhow::Error::from(Coded::bare(PLUGIN_NO_UI)));
    };
    host.call(args).await
}

pub fn hash_of_item(item: &FileMeta, key: HashKey) -> Option<String> {
    match key {
        HashKey::Md5 => item.md5.clone(),
        HashKey::Xxh => item.xxh.clone(),
    }
}

fn hashed_file_url(json_url: &str, hash: &str) -> String {
    let url = url::Url::parse(json_url).ok();
    if let Some(url) = url {
        let path = url.path();
        let dir = path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        return format!("{}{dir}/hashed/{hash}", {
            let mut origin = format!("{}://{}", url.scheme(), url.host_str().unwrap_or(""));
            if let Some(port) = url.port() {
                origin.push_str(&format!(":{port}"));
            }
            origin
        });
    }
    json_url.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_location_keeps_request_range() {
        let loc = FileLocation::remote(
            "https://x.example/file".to_string(),
            10,
            5,
            false,
            Some("10-14".to_string()),
        );
        assert_eq!(loc.request_range.as_deref(), Some("10-14"));
        let hashed = FileLocation::remote("https://x.example/a".to_string(), 0, 0, false, None);
        assert_eq!(hashed.request_range.as_deref(), Some("0-"));
    }

    #[test]
    fn plugin_prefix_needs_js() {
        assert!(needs_js_plugin("plugin-foo+https://example.com/app.exe"));
        assert!(needs_js_plugin(
            "dfs2+plugin-foo+https://example.com/app.exe"
        ));
        let parsed = parse_source("plugin-foo+https://example.com/app.exe").unwrap();
        assert!(matches!(
            parsed,
            ParsedSource::Plugin { name, .. } if name == "foo"
        ));
    }

    #[test]
    fn github_and_http_skip_js_plugin() {
        assert!(!needs_js_plugin(
            "plugin-github+https://github.com/a/b/releases/download/${version}/app.exe"
        ));
        assert!(!needs_js_plugin(
            "https://github.com/a/b/releases/download/${version}/app.exe"
        ));
        assert!(!needs_js_plugin("https://example.com/app.exe"));
        assert!(!needs_js_plugin(
            "dfs2+hashed+https://example.com/meta.json"
        ));
    }

    #[test]
    fn forced_github_plugin_on_non_github_host() {
        let url = r#"plugin-github+https://cnb.cool/bettergi/better-genshin-impact/-/releases/download/v${version}/BetterGI.Install.${version}.exe#versionRegex=v([0-9]%2B\.[0-9]%2B\.[0-9]%2B)&cacheTime=5"#;
        assert!(!needs_js_plugin(url));
        let parsed = parse_source(url).unwrap();
        assert!(
            matches!(parsed, ParsedSource::GitHub { .. }),
            "expected GitHub variant, got {parsed:?}"
        );
    }

    /// The packed index loads in two plain range GETs on the package URL:
    /// first the 256-byte layout header, then the index window it declares.
    #[tokio::test]
    async fn packed_index_fetches_header_then_index() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let tlv = |name: &[u8], data: &[u8]| {
            let mut out = b"!IN\0".to_vec();
            out.extend((name.len() as u16).to_be_bytes());
            out.extend(name);
            out.extend((data.len() as u32).to_be_bytes());
            out.extend(data);
            out
        };
        let meta_tlv = tlv(b"\0META", br#"{"tag_name":"v9","hashed":[]}"#);
        // header: layout marker + base_end=512, index_len covers the meta TLV
        let mut blob = vec![0u8; 256];
        blob[..18].copy_from_slice(b"!KachinaInstaller!");
        let mut at = 18;
        for value in [512u32, 0, 0, meta_tlv.len() as u32, 0] {
            blob[at..at + 4].copy_from_slice(&value.to_be_bytes());
            at += 4;
        }
        blob.resize(512 + meta_tlv.len(), 0);
        blob[512..].copy_from_slice(&meta_tlv);
        let blob = std::sync::Arc::new(blob);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap();
        let gets = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let server = tokio::spawn({
            let gets = gets.clone();
            async move {
                loop {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let (gets, blob) = (gets.clone(), blob.clone());
                    tokio::spawn(async move {
                        let mut head = Vec::new();
                        while !head.ends_with(b"\r\n\r\n") {
                            head.push(socket.read_u8().await.unwrap());
                        }
                        let head = String::from_utf8(head).unwrap();
                        let range = head
                            .to_ascii_lowercase()
                            .lines()
                            .find_map(|l| l.strip_prefix("range: bytes=").map(str::to_string))
                            .unwrap();
                        gets.lock().unwrap().push(range.clone());
                        let (start, end) = range.split_once('-').unwrap();
                        let (start, end): (usize, usize) =
                            (start.parse().unwrap(), end.parse().unwrap());
                        let body = &blob[start..=end];
                        let res = format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", blob.len(), body.len());
                        let _ = socket.write_all(res.as_bytes()).await;
                        let _ = socket.write_all(body).await;
                    });
                }
            }
        });
        let api = format!("http://{host}/blob");
        let mut ctx = SourceCtx::default();
        let meta = refresh_packed_index(&api, &mut ctx).await.unwrap();
        server.abort();
        assert_eq!(meta.tag_name, "v9");
        assert_eq!(
            *gets.lock().unwrap(),
            vec![
                "0-255".to_string(),
                format!("{}-{}", 512, 512 + meta_tlv.len() - 1)
            ]
        );
    }

    /// A window the server cannot sign in one URL surfaces its refusal code
    /// to the caller, so the merged task falls back instead of retrying the
    /// same range.
    #[tokio::test]
    async fn unsatisfiable_range_surfaces_its_code() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    while !head.ends_with(b"\r\n\r\n") {
                        head.push(socket.read_u8().await.unwrap());
                    }
                    let body = format!(
                        "{{\"urls\":{{\"0-99\":{{\"url\":\"http://{host}/blob\"}},\"100-199\":{{\"error\":\"{}\"}}}}}}",
                        crate::dfs::RANGE_NOT_SATISFIABLE
                    );
                    let res = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(res.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        let mut ctx = SourceCtx::default();
        ctx.parsed = Some(ParsedSource::Http {
            remote: RemoteKind::Dfs2,
            storage: StorageKind::Hashed,
            url: format!("http://{host}/meta"),
        });
        ctx.dfs2 = Some(Dfs2Session {
            api_url: format!("http://{host}/meta"),
            session_id: "s".into(),
            base_url: format!("http://{host}"),
            res_id: "r".into(),
        });
        let urls = resolve_range_urls(&ctx, &[(0, 100), (100, 100)]).await;
        server.abort();
        assert_eq!(
            urls[0].as_ref().unwrap(),
            &format!("http://{host}/blob")
        );
        let err = urls[1].as_ref().unwrap_err().clone();
        assert!(err.contains(crate::dfs::RANGE_NOT_SATISFIABLE));
        // the merged executor meets the refusal as a plain message
        assert!(crate::dfs::is_range_not_satisfiable(&anyhow::Error::msg(err)));
    }

    #[tokio::test]
    async fn dfs2_metadata_populates_merge_windows() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap();
        let body = "{\"resource_version\":\"v9\",\"name\":\"r\",\"data\":{\"index\":{\"\\u0000META\":{\"name\":\"\\u0000META\",\"offset\":1000,\"raw_offset\":0,\"size\":100}},\"metadata\":{\"tag_name\":\"v9\",\"hashed\":[],\"data_split_hint\":[[0,500],[500,2000]]},\"installer_end\":500}}".to_string();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let body = body.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    while !head.ends_with(b"\r\n\r\n") {
                        head.push(socket.read_u8().await.unwrap());
                    }
                    let res = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(res.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        let mut ctx = SourceCtx::default();
        let meta = fetch_dfs2_metadata(&format!("http://{host}/meta"), &mut ctx)
            .await
            .unwrap();
        server.abort();
        assert_eq!(meta.tag_name, "v9");
        // data_end = 1000 + 100 = 1100
        assert_eq!(ctx.merge_windows, Some(vec![(1100, 1600), (1600, 3100)]));
    }

    fn extent(offset: u64, len: u64, path: &str) -> Extent {
        Extent {
            offset,
            len,
            phys_offset: 0,
            path: path.to_string(),
        }
    }

    #[test]
    fn restore_local_package_clears_remote_layout() {
        let mut ctx = SourceCtx::default();
        ctx.extents = Some(vec![extent(0, 10, "cas/a")]);
        ctx.extent_base = "http://x".to_string();
        ctx.merge_windows = Some(vec![(0, 10)]);
        ctx.restore_local_package(None, None);
        assert!(ctx.extents.is_none());
        assert!(ctx.extent_base.is_empty());
        assert!(ctx.merge_windows.is_none());
    }

    #[test]
    fn extent_url_rejects_empty_and_overflowing_ranges() {
        let extents = vec![extent(0, 100, "cas/a")];
        assert!(extent_url(&extents, "http://x", 0, 0).is_err());
        assert!(extent_url(&extents, "http://x", 50, 0).is_err());
        assert!(extent_url(&extents, "http://x", u64::MAX, 2).is_err());
        assert!(extent_url(&extents, "http://x", 0, 10).is_ok());
    }

    #[test]
    fn windows_fallback_derives_from_extents_and_keeps_hint() {
        let mut ctx = SourceCtx::default();
        ctx.extents = Some(vec![extent(0, 100, "cas/a"), extent(100, 50, "cas/b")]);
        derive_windows_from_extents(&mut ctx);
        // 相邻 extent 边界保留为不可合并线
        assert_eq!(ctx.merge_windows, Some(vec![(0, 100), (100, 150)]));
        ctx.merge_windows = Some(vec![(0, 1)]);
        derive_windows_from_extents(&mut ctx);
        assert_eq!(ctx.merge_windows, Some(vec![(0, 1)]));
    }

    #[tokio::test]
    async fn extents_missing_file_does_not_fall_back_to_hashed_url() {
        let mut ctx = SourceCtx::default();
        ctx.parsed = Some(parse_source("https://example.com/v2.json").unwrap());
        ctx.extents = Some(vec![extent(0, 100, "cas/a")]);
        let err = resolve_file_location(&ctx, "deadbeef", false)
            .await
            .unwrap_err();
        assert!(format!("{err:?}").contains("no file"));
    }

    #[test]
    fn plugin_metadata_sets_merge_windows() {
        let data = "{\"index\":{\"k\":{\"name\":\"\\u0000META\",\"offset\":200,\"raw_offset\":190,\"size\":50}},\"metadata\":{\"tag_name\":\"v1\",\"hashed\":[],\"data_split_hint\":[[0,100]]},\"installer_end\":100}".to_string();
        let mut ctx = SourceCtx::default();
        apply_plugin_metadata(&mut ctx, data).unwrap();
        // data_end = 200 + 50 = 250，hint 平移到 [250, 350)
        assert_eq!(ctx.merge_windows, Some(vec![(250, 350)]));
    }
    /// 逻辑结束位置溢出的 extent 必须在入库前被拒绝，而不是在窗口派生时 panic。
    #[tokio::test]
    async fn extent_doc_rejects_overflowing_end() {
        let mut ctx = SourceCtx::default();
        let doc = serde_json::json!({
            "extents": [{"offset": u64::MAX, "len": 2, "phys_offset": 0, "path": "cas/x"}],
            "index": {},
            "metadata": {"tag_name": "v1"}
        });
        assert!(apply_extent_doc(&doc, "https://example.com/v2.json", &mut ctx)
            .await
            .is_err());
    }
}

