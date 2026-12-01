//! Writing one staged file from a packed, remote or merged source.
//!
//! Network sources are opened as raw byte streams in the async context and
//! bridged into a blocking task; local blocks are read straight from the
//! mapped package. Decompression, patching, hashing, the read back that checks
//! what the file system holds, and the final `FlushFileBuffers` all happen in
//! that task on the one handle the file was created with, so a staged file is
//! opened and closed exactly once.

use crate::utils::code::{
    code_for_local_io, extract, Attach, Cancelled, Extracted, FILE_IO_FAILED, HASH_MISMATCH,
};
use crate::verified_write::{
    copy_into, is_cancel, Expected, Failure, HashingWriter, ProgressReader,
};
use crate::{
    dfs::{apply_insight_error, InsightItem},
    fs::{create_resolved_stream, create_staged_file_blocking, ClassifiedNetworkError},
    ipc::{progress_notify, IpcError, Progress, ProgressNotify},
    utils::{error::TAResult, net_failure::NetFailure},
};

use super::file_progress::Reporter;
use anyhow::{Context, Result};
use fmmap::tokio::AsyncMmapFileExt;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io::{BufRead, BufWriter, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use tokio::io::AsyncReadExt;

fn default_as_false() -> bool {
    false
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct InstallResult {
    pub bytes_transferred: usize,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct MultichunkResult {
    pub results: Vec<Result<usize, IpcError>>,
    pub insight: InsightItem,
}

#[derive(serde::Deserialize, serde::Serialize, Clone, Debug)]
pub enum InstallFileSource {
    Sliced {
        parts: Vec<(u64, u64)>,
        skip_decompress: bool,
    },
    Url {
        url: String,
        offset: usize,
        size: usize,
        #[serde(default = "default_as_false")]
        skip_decompress: bool,
        #[serde(default)]
        request_range: Option<String>,
    },
    Local {
        offset: usize,
        size: usize,
        #[serde(default = "default_as_false")]
        skip_decompress: bool,
    },
}

impl InstallFileSource {
    pub(crate) fn is_local(&self) -> bool {
        matches!(self, Self::Local { .. })
    }

    fn part_count(&self) -> usize {
        match self {
            Self::Sliced { parts, .. } => parts.len(),
            Self::Url { .. } => 1,
            Self::Local { .. } => 0,
        }
    }

    fn skips_decompress(&self) -> bool {
        match self {
            Self::Sliced {
                skip_decompress, ..
            }
            | Self::Url {
                skip_decompress, ..
            }
            | Self::Local {
                skip_decompress, ..
            } => *skip_decompress,
        }
    }

    /// Package range of a merged-request member: a single-part `Sliced` source.
    fn positioned(&self) -> (usize, usize) {
        match self {
            Self::Sliced { parts, .. } if parts.len() == 1 => {
                (parts[0].0 as usize, parts[0].1 as usize)
            }
            _ => unreachable!("merged member is not a single package range"),
        }
    }
}

#[derive(serde::Deserialize, serde::Serialize, Clone, Debug)]
pub enum InstallFileMode {
    Direct(InstallFileSource),
    Patch {
        source: InstallFileSource,
        diff_size: usize,
    },
    HybridPatch {
        diff: InstallFileSource,
        source: InstallFileSource,
        diff_size: usize,
        base_size: u64,
    },
}

impl InstallFileMode {
    /// The stream read first: the file itself, the patch, or the hybrid diff.
    pub(crate) fn primary(&self) -> &InstallFileSource {
        match self {
            Self::Direct(source) | Self::Patch { source, .. } => source,
            Self::HybridPatch { diff, .. } => diff,
        }
    }

    /// True when this install reads any bytes over HTTP. A local patch, or a
    /// hybrid whose base and diff are both local, does not take a request slot.
    pub(crate) fn uses_network(&self) -> bool {
        match self {
            Self::Direct(source) | Self::Patch { source, .. } => !source.is_local(),
            Self::HybridPatch { diff, source, .. } => !diff.is_local() || !source.is_local(),
        }
    }

    /// Denominator of the file's progress: output bytes for a direct copy,
    /// diff bytes for a patch, base plus diff bytes for a hybrid.
    pub(crate) fn transfer_total(&self, output_size: u64) -> u64 {
        match self {
            Self::Direct(_) => output_size,
            Self::Patch { diff_size, .. } => *diff_size as u64,
            Self::HybridPatch {
                diff_size,
                base_size,
                ..
            } => *diff_size as u64 + *base_size,
        }
    }
}

#[derive(serde::Deserialize, serde::Serialize, Clone, Debug)]
pub struct InstallFileArgs {
    pub mode: InstallFileMode,
    /// Output path under the staging directory's `new\`. Never a path inside
    /// the install directory.
    pub target: String,
    pub output_size: u64,
    /// The file currently in the install directory; the base for `Patch`.
    pub old: Option<String>,
    pub md5: Option<String>,
    pub xxh: Option<String>,
    pub clear_installer_index_mark: Option<bool>,
    /// Retries already consumed before this call (e.g. inherited by a member
    /// falling back from a merged group).
    #[serde(default)]
    pub initial_used: u8,
}

impl InstallFileArgs {
    fn expected(&self) -> Expected {
        Expected {
            size: self.output_size,
            md5: self.md5.clone(),
            xxh: self.xxh.clone(),
        }
    }

    fn clears_layout(&self) -> bool {
        self.clear_installer_index_mark.unwrap_or(false)
    }
}

/// Deletes the file when dropped.
pub(crate) struct TemporaryFile(pub(crate) PathBuf);
impl TemporaryFile {
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TemporaryFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

type InsightHandle = Option<Arc<Mutex<InsightItem>>>;
type SyncInput = Box<dyn Read + Send>;

fn fail_with_insight(
    err: anyhow::Error,
    handle: &InsightHandle,
) -> crate::utils::error::TACommandError {
    if let Some(handle) = handle {
        if !altered_after_write(&err) {
            if let Ok(mut insight) = handle.lock() {
                apply_insight_error(&mut insight, &err);
            }
        }
        crate::utils::error::TACommandError::with_insight_handle(err, handle.clone())
    } else {
        crate::utils::error::TACommandError::new(err)
    }
}

fn write_failure(failure: Failure, target: &Path) -> anyhow::Error {
    match failure {
        Failure::Cancelled => Cancelled.into(),
        Failure::Read(e) => source_failure(e),
        Failure::Write(e) => {
            let code = code_for_local_io(&e);
            anyhow::Error::new(e).context("WRITE_TARGET_ERR").attach(code)
        }
        Failure::Size { expected, actual } => anyhow::anyhow!(
            "File {} size mismatch: expected {expected} bytes, got {actual}",
            target.display()
        )
        .attach(HASH_MISMATCH),
        Failure::Hash { expected, actual } => anyhow::anyhow!(
            "File {} hash mismatch: expected {expected}, got {actual}",
            target.display()
        )
        .attach(HASH_MISMATCH),
        Failure::ReadBack(e) => {
            let code = code_for_local_io(&e);
            anyhow::Error::new(e).context("VERIFY_TARGET_ERR").attach(code)
        }
        Failure::Altered { written, read } => anyhow::Error::new(AlteredAfterWrite {
            target: target.display().to_string(),
            written,
            read,
        })
        .attach(HASH_MISMATCH),
    }
}

/// The staged file read back differently from what was written. The source
/// delivered the right bytes (they passed the size and hash checks on the way
/// in), so the fault is on this machine: the file is retried like any
/// `HASH_MISMATCH`, and no download request's insight records it.
#[derive(Debug)]
struct AlteredAfterWrite {
    target: String,
    written: String,
    read: String,
}

impl std::fmt::Display for AlteredAfterWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "File {} read back as {}, written as {}",
            self.target, self.read, self.written
        )
    }
}

impl std::error::Error for AlteredAfterWrite {}

fn altered_after_write(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|e| e.downcast_ref::<AlteredAfterWrite>().is_some())
}

/// A failed read of the input. Data the decoder rejected is `HASH_MISMATCH`:
/// the source delivered all its bytes, so the bytes are wrong, as when the
/// hash does not match. Anything else (a network failure, a local read error,
/// a cancel) passes through, and the caller infers its code.
fn source_failure(e: std::io::Error) -> anyhow::Error {
    let Some(payload) = e.get_ref() else {
        return anyhow::Error::new(e);
    };
    if !payload.is::<Undecodable>() {
        return anyhow::Error::new(e);
    }
    let undecodable = e
        .into_inner()
        .and_then(|p| p.downcast::<Undecodable>().ok())
        .expect("payload checked above");
    anyhow::Error::new(*undecodable).attach(HASH_MISMATCH)
}

/// Compressed data the zstd decoder rejected, as opposed to a failed read of
/// the source under it.
#[derive(Debug)]
struct Undecodable {
    /// Source bytes handed to the decoder when it gave up; the rejected data
    /// lies before this point. `None` when the frame runs past the end of the
    /// source, which says nothing about where the data went wrong.
    before: Option<u64>,
    cause: std::io::Error,
}

impl std::fmt::Display for Undecodable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DECOMPRESS_ERR")
    }
}

impl std::error::Error for Undecodable {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

/// Read buffer in front of the decoder.
const READ_BUFFER: usize = 8 * 1024;

/// How far before [`Undecodable::before`] the rejected data can lie. zstd
/// decodes a block (at most 128 KiB, plus a 3-byte header) only once it holds
/// all of it, and a damaged block header almost always shows up by the next
/// block; the read buffer adds its size.
pub(super) const UNDECODABLE_REACH: u64 = 2 * (128 * 1024 + 3) + READ_BUFFER as u64;

/// The decoder's source: counts the bytes handed out and notes whether the
/// last read failed in the source itself.
struct Traced<R> {
    inner: R,
    taken: u64,
    seen: u64,
    failed: bool,
}

impl<R: BufRead> Read for Traced<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf).inspect_err(|_| self.failed = true)?;
        self.taken += n as u64;
        self.seen = self.seen.max(self.taken);
        Ok(n)
    }
}

impl<R: BufRead> BufRead for Traced<R> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        match self.inner.fill_buf() {
            Ok(buf) => {
                self.seen = self.seen.max(self.taken + buf.len() as u64);
                Ok(buf)
            }
            Err(e) => {
                self.failed = true;
                Err(e)
            }
        }
    }

    fn consume(&mut self, n: usize) {
        self.taken += n as u64;
        self.inner.consume(n);
    }
}

struct UnboundedFlag {
    url: String,
    active: Arc<AtomicBool>,
}

/// zstd over a source. The source's own read errors pass through unchanged;
/// errors the decoder raises itself become [`Undecodable`], or a short body
/// when a network response declared no length (`unbounded`, its sanitized
/// URL): there the frame running past the end means the body was cut off.
struct Decoded<R: BufRead> {
    decoder: zstd::stream::read::Decoder<'static, Traced<R>>,
    unbounded: Option<UnboundedFlag>,
}

impl<R: BufRead> Read for Decoded<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.decoder.get_mut().failed = false;
        self.decoder.read(buf).map_err(|cause| {
            let source = self.decoder.get_ref();
            if source.failed {
                return cause;
            }
            let ran_out = cause.kind() == std::io::ErrorKind::UnexpectedEof;
            match &self.unbounded {
                Some(u) if ran_out && u.active.load(Ordering::Relaxed) => {
                    std::io::Error::other(ClassifiedNetworkError {
                        failure: NetFailure::short_body(),
                        original_error: Box::new(cause),
                        url: u.url.clone(),
                    })
                }
                _ => std::io::Error::other(Undecodable {
                    before: (!ran_out).then_some(source.seen),
                    cause,
                }),
            }
        })
    }
}

/// A source opened for reading: packed blocks are slices of the mapped
/// package, everything else is a raw (still compressed) stream.
enum RawSource {
    Bytes(&'static [u8]),
    /// `unbounded`: see [`Decoded`].
    Stream {
        stream: Box<dyn tokio::io::AsyncRead + Unpin + Send>,
        unbounded: Option<UnboundedFlag>,
    },
}

impl RawSource {
    fn stream(stream: Box<dyn tokio::io::AsyncRead + Unpin + Send>) -> Self {
        Self::Stream {
            stream,
            unbounded: None,
        }
    }
}

/// Per-request delivered byte intervals of a streamed source.
struct SlicedParts {
    insights: super::download::PartInsights,
}

fn fail_parts(
    err: anyhow::Error,
    parts: &Option<SlicedParts>,
) -> crate::utils::error::TACommandError {
    if let Some(parts) = parts {
        parts.blame(&err);
    }
    crate::utils::error::TACommandError::new(err)
}

impl SlicedParts {
    /// Records wrong data (`HASH_MISMATCH`) on every request whose delivered
    /// bytes can have caused it: those within [`UNDECODABLE_REACH`] before
    /// where the decoder gave up, or every request that delivered bytes when
    /// nothing narrows it down (a hash mismatch or frame past end).
    fn blame(&self, err: &anyhow::Error) {
        if !matches!(extract(err), Extracted::Coded(c) if c.code == HASH_MISMATCH)
            || altered_after_write(err)
        {
            return;
        }
        let before = err
            .chain()
            .find_map(|e| e.downcast_ref::<Undecodable>())
            .and_then(|u| u.before);
        let insights = self.insights.lock().unwrap_or_else(|e| e.into_inner());
        for seg in insights.iter() {
            if seg.start >= seg.end {
                continue;
            }
            let suspect = before
                .is_none_or(|b| seg.start < b && b.saturating_sub(UNDECODABLE_REACH) < seg.end);
            if suspect {
                if let Ok(mut item) = seg.insight.lock() {
                    apply_insight_error(&mut item, err);
                }
            }
        }
    }
}

async fn open_source_with_budget(
    source: &InstallFileSource,
    used: Vec<u8>,
) -> TAResult<(
    RawSource,
    Option<SlicedParts>,
    Option<super::download::PartAttemptHandle>,
)> {
    match source {
        InstallFileSource::Sliced { parts, .. } => {
            let (reader, insights, handle) = super::download::stream_parts(
                super::download::StreamSpec::Sliced(parts.clone()),
                used,
            );
            Ok((
                RawSource::stream(reader),
                Some(SlicedParts { insights }),
                Some(handle),
            ))
        }
        InstallFileSource::Url {
            url,
            offset,
            size,
            request_range,
            ..
        } => {
            let (reader, insights, handle) = super::download::stream_parts(
                super::download::StreamSpec::Url {
                    url: url.clone(),
                    offset: *offset,
                    size: *size,
                    request_range: request_range.clone(),
                },
                used,
            );
            let unbounded = (*size == 0).then(|| UnboundedFlag {
                url: crate::utils::url::sanitize_url_for_logging(url),
                active: handle.unbounded.clone(),
            });
            Ok((
                RawSource::Stream {
                    stream: reader,
                    unbounded,
                },
                Some(SlicedParts { insights }),
                Some(handle),
            ))
        }
        InstallFileSource::Local { offset, size, .. } => {
            let mmap = crate::local::mmap().await;
            let bytes = mmap
                .as_slice()
                .get(*offset..offset + size)
                .context("MMAP_ERR")?;
            Ok((RawSource::Bytes(bytes), None, None))
        }
    }
}

/// zstd runs in the reading thread; each block is one zstd frame.
fn decoded<R: BufRead + Send + 'static>(
    reader: R,
    decompress: bool,
    unbounded: Option<UnboundedFlag>,
) -> Result<SyncInput> {
    if !decompress {
        return Ok(Box::new(reader));
    }
    let source = Traced {
        inner: reader,
        taken: 0,
        seen: 0,
        failed: false,
    };
    let decoder = zstd::stream::read::Decoder::with_buffer(source)?.single_frame();
    Ok(Box::new(Decoded { decoder, unbounded }))
}

/// Blocking reader over a source. Streams are bridged here, in the async
/// context the bridge needs.
fn sync_input(raw: RawSource, decompress: bool) -> Result<SyncInput> {
    match raw {
        RawSource::Bytes(bytes) => decoded(std::io::Cursor::new(bytes), decompress, None),
        RawSource::Stream { stream, unbounded } => decoded(
            std::io::BufReader::with_capacity(
                READ_BUFFER,
                tokio_util::io::SyncIoBridge::new(stream),
            ),
            decompress,
            unbounded,
        ),
    }
}

fn owned_input(bytes: Vec<u8>, decompress: bool) -> Result<SyncInput> {
    decoded(std::io::Cursor::new(bytes), decompress, None)
}

async fn open_input_with_budget(
    source: &InstallFileSource,
    used: Vec<u8>,
) -> TAResult<(
    SyncInput,
    Option<SlicedParts>,
    Option<super::download::PartAttemptHandle>,
)> {
    let (raw, parts, attempt) = open_source_with_budget(source, used).await?;
    match sync_input(raw, !source.skips_decompress()) {
        Ok(input) => Ok((input, parts, attempt)),
        Err(e) => {
            if let Some(attempt) = attempt {
                let _ = attempt.finish(false).await;
            }
            Err(fail_parts(e.attach(HASH_MISMATCH), &parts))
        }
    }
}

/// Starts `work` on the blocking pool with the download job's cancellation
/// (when the caller runs inside one; the job is a task-local, so it is read
/// here, not in the blocking thread). Any failure deletes `target`.
fn spawn_job<T: Send + 'static>(
    target: PathBuf,
    work: impl FnOnce(&dyn Fn() -> bool) -> Result<T> + Send + 'static,
) -> tokio::task::JoinHandle<Result<T>> {
    let stop = super::download::CURRENT
        .try_with(|ctx| ctx.stop.clone())
        .ok();
    tokio::task::spawn_blocking(move || {
        let cancelled = || stop.as_ref().is_some_and(|s| s.is_cancelled());
        let res = work(&cancelled);
        if res.is_err() {
            let _ = std::fs::remove_file(&target);
        }
        res
    })
}

async fn run_blocking<T: Send + 'static>(
    target: &Path,
    work: impl FnOnce(&dyn Fn() -> bool) -> Result<T> + Send + 'static,
) -> Result<T> {
    spawn_job(target.to_path_buf(), work)
        .await
        .context("INSTALL_THREAD_ERR")
        .and_then(|r| r)
}

type StagedWriter<'a> = HashingWriter<'a, BufWriter<std::fs::File>>;

fn staged_writer<'a>(
    args: &InstallFileArgs,
    target: &Path,
    cancelled: &'a dyn Fn() -> bool,
) -> Result<StagedWriter<'a>> {
    let file = create_staged_file_blocking(target)?;
    Ok(HashingWriter::new(
        BufWriter::with_capacity(256 * 1024, file),
        args.expected(),
        args.clears_layout(),
        cancelled,
    ))
}

/// Check the written content, read it back, flush it to disk and close it, all
/// on the handle it was written through. The read back checks what the file
/// system holds after the write buffer, the page cache and any filter driver.
/// The flush is there because rename is atomic only for metadata: an
/// unflushed file swapped in right before power loss would come back
/// truncated.
fn commit_output(writer: StagedWriter<'_>, target: &Path) -> Result<u64> {
    let (file, written) = writer
        .finish_verified()
        .map_err(|f| write_failure(f, target))?;
    file.sync_all()
        .context("SYNC_TARGET_ERR")
        .attach(FILE_IO_FAILED)?;
    Ok(written.bytes)
}

fn write_direct(
    input: &mut dyn Read,
    args: &InstallFileArgs,
    target: &Path,
    reporter: &Reporter,
    cancelled: &dyn Fn() -> bool,
) -> Result<usize> {
    let mut writer = staged_writer(args, target, cancelled)?
        .with_progress(|written| reporter.bytes(written as usize));
    copy_into(input, &mut writer).map_err(|f| write_failure(f, target))?;
    Ok(commit_output(writer, target)? as usize)
}

/// Apply `diff` to `old`, writing the result to `target`. Progress follows
/// the diff bytes read, matching the `transfer_total` of a patch.
#[allow(clippy::too_many_arguments)] // one patch job; the values come from different places
fn write_patched(
    old: &mut (impl Read + Seek),
    old_size: u64,
    diff: impl Read,
    diff_size: usize,
    args: &InstallFileArgs,
    target: &Path,
    reporter: &Reporter,
    cancelled: &dyn Fn() -> bool,
) -> Result<()> {
    let mut writer = staged_writer(args, target, cancelled)?;
    let diff = ProgressReader::new(diff, diff_size as u64, |read| reporter.bytes(read as usize));
    hpatch_sys::safe_patch_single_stream(&mut writer, diff, diff_size, old, old_size as usize)
        .map_err(|e| {
            if is_cancel(&e) {
                Cancelled.into()
            } else {
                // the readers' own errors come back as they were raised, so a
                // network cancel or reset, or an undecodable diff, is still
                // recognised; plain local I/O errors get a local error code,
                // and hpatch algorithm failures get HASH_MISMATCH
                let is_carrier = e.kind() == std::io::ErrorKind::Other
                    && e.raw_os_error().is_none()
                    && e.get_ref().is_some();
                let is_shared = e
                    .get_ref()
                    .is_some_and(|p| p.is::<super::download::SharedError>());
                let has_net = crate::utils::net_failure::find(&e).is_some();
                let local_code = (!is_carrier && !has_net).then(|| code_for_local_io(&e));
                let is_hpatch_failure = is_carrier && !is_shared && !has_net;
                let err = source_failure(e).context("PATCH_FAILED_ERR");
                if let Some(code) = local_code {
                    err.attach(code)
                } else if is_hpatch_failure {
                    err.attach(HASH_MISMATCH)
                } else {
                    err
                }
            }
        })?;
    commit_output(writer, target)?;
    Ok(())
}

fn open_old(args: &InstallFileArgs) -> Result<(std::fs::File, u64)> {
    let path = args
        .old
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("patch without an old file"))?;
    let file = std::fs::File::open(path).map_err(|e| {
        let code = code_for_local_io(&e);
        anyhow::Error::new(e).context("OPEN_TARGET_ERR").attach(code)
    })?;
    let size = file
        .metadata()
        .map_err(|e| {
            let code = code_for_local_io(&e);
            anyhow::Error::new(e)
                .context("GET_TARGET_SIZE_ERR")
                .attach(code)
        })?
        .len();
    Ok((file, size))
}

fn work_total(args: &InstallFileArgs) -> u64 {
    args.mode.transfer_total(args.output_size)
}

fn is_fatal_local_or_cancel(err: &anyhow::Error) -> bool {
    matches!(extract(err), Extracted::Cancelled) || crate::utils::code::is_fatal_local(err)
}

fn is_hash_mismatch(err: &anyhow::Error) -> bool {
    matches!(extract(err), Extracted::Coded(c) if c.code == HASH_MISMATCH)
}

fn is_short_body(err: &anyhow::Error) -> bool {
    crate::utils::net_failure::find(err.as_ref()).is_some_and(|f| f.tag == "NET_SHORT_BODY")
}

/// Charges 1 retry to every part requested during the failed attempt and
/// returns whether all parts remain within the `1 + max_retries` budget.
fn consume_attempt_retry(
    part_used: &mut Vec<u8>,
    outcome: super::download::PartAttemptOutcome,
    max_retries: Option<u8>,
) -> bool {
    *part_used = outcome.used;
    for (u, &req) in part_used.iter_mut().zip(&outcome.requested) {
        if req {
            *u = u.saturating_add(1);
        }
    }
    let session_stopped = super::download::CURRENT
        .try_with(|c| c.stop.is_cancelled())
        .unwrap_or(false);
    max_retries.is_some_and(|n| !session_stopped && part_used.iter().all(|&u| u <= n))
}

pub async fn ipc_install_file(
    args: InstallFileArgs,
    notify: ProgressNotify,
) -> TAResult<InstallResult> {
    let target = PathBuf::from(&args.target);
    let reporter = Reporter::new(work_total(&args), notify);
    let bytes_transferred = match args.mode.clone() {
        InstallFileMode::Direct(source) => {
            let max_retries = super::download::CURRENT
                .try_with(|c| c.session.max_retries)
                .ok();
            let part_count = source.part_count();
            if part_count > 0 && max_retries.is_some_and(|n| args.initial_used > n) {
                return Err(anyhow::anyhow!("part retry budget exhausted").into());
            }
            let mut part_used = vec![args.initial_used; part_count];
            let mut first_attempt = true;
            loop {
                if first_attempt {
                    reporter.segment();
                    first_attempt = false;
                } else {
                    reporter.reset();
                }
                let (mut input, parts, attempt) =
                    open_input_with_budget(&source, part_used.clone()).await?;
                let (job_args, job_target, job_reporter) =
                    (args.clone(), target.clone(), reporter.clone());
                let res = run_blocking(&target, move |cancelled| {
                    write_direct(
                        &mut *input,
                        &job_args,
                        &job_target,
                        &job_reporter,
                        cancelled,
                    )
                })
                .await;
                match res {
                    Ok(written) => {
                        if let Some(attempt) = attempt {
                            attempt.finish(true).await?;
                        }
                        break written;
                    }
                    Err(err) => {
                        let outcome = match attempt {
                            Some(attempt) => Some(attempt.finish(false).await?),
                            None => None,
                        };
                        let ta_err = fail_parts(err, &parts);
                        if is_fatal_local_or_cancel(&ta_err.error) {
                            return Err(ta_err);
                        }
                        if let Some(outcome) = outcome {
                            if !is_hash_mismatch(&ta_err.error) && !is_short_body(&ta_err.error) {
                                return Err(ta_err);
                            }
                            if consume_attempt_retry(&mut part_used, outcome, max_retries) {
                                tracing::warn!(
                                    "attempt failure on {}, retrying whole file (part_used={:?}, max={:?}): {:#}",
                                    args.target,
                                    part_used,
                                    max_retries,
                                    ta_err.error
                                );
                                continue;
                            }
                            return Err(ta_err);
                        }
                        return Err(ta_err);
                    }
                }
            }
        }
        InstallFileMode::Patch { source, diff_size } => {
            let max_retries = super::download::CURRENT
                .try_with(|c| c.session.max_retries)
                .ok();
            let part_count = source.part_count();
            if part_count > 0 && max_retries.is_some_and(|n| args.initial_used > n) {
                return Err(anyhow::anyhow!("part retry budget exhausted").into());
            }
            let mut part_used = vec![args.initial_used; part_count];
            let mut first_attempt = true;
            loop {
                if first_attempt {
                    reporter.segment();
                    first_attempt = false;
                } else {
                    reporter.reset();
                }
                let (diff, parts, attempt) =
                    open_input_with_budget(&source, part_used.clone()).await?;
                let (job_args, job_target, job_reporter) =
                    (args.clone(), target.clone(), reporter.clone());
                let res = run_blocking(&target, move |cancelled| {
                    let (mut old, old_size) = open_old(&job_args)?;
                    write_patched(
                        &mut old,
                        old_size,
                        diff,
                        diff_size,
                        &job_args,
                        &job_target,
                        &job_reporter,
                        cancelled,
                    )
                })
                .await;
                match res {
                    Ok(()) => {
                        if let Some(attempt) = attempt {
                            attempt.finish(true).await?;
                        }
                        break diff_size;
                    }
                    Err(err) => {
                        let outcome = match attempt {
                            Some(attempt) => Some(attempt.finish(false).await?),
                            None => None,
                        };
                        let ta_err = fail_parts(err, &parts);
                        if !is_fatal_local_or_cancel(&ta_err.error)
                            && !is_hash_mismatch(&ta_err.error)
                            && is_short_body(&ta_err.error)
                        {
                            if let Some(outcome) = outcome {
                                if consume_attempt_retry(&mut part_used, outcome, max_retries) {
                                    tracing::warn!(
                                        "short patch body on {}, retrying patch (part_used={:?}, max={:?}): {:#}",
                                        args.target,
                                        part_used,
                                        max_retries,
                                        ta_err.error
                                    );
                                    continue;
                                }
                            }
                        }
                        return Err(ta_err);
                    }
                }
            }
        }
        InstallFileMode::HybridPatch {
            diff,
            source,
            diff_size,
            ..
        } => {
            reporter.segment();
            // the packed base is extracted next to the output; the patch then
            // reads it back through the same handle as its old file
            let mut base = target.as_os_str().to_owned();
            base.push(".hybrid-base");
            let base = TemporaryFile(PathBuf::from(base));
            let base_parts = source.part_count();
            let (mut base_input, base_parts_insight, base_attempt) =
                open_input_with_budget(&source, vec![0; base_parts]).await?;
            let (base_path, job_reporter) = (base.path().to_path_buf(), reporter.clone());
            let base_res = run_blocking(&target, move |cancelled| {
                let mut base_file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&base_path)
                    .map_err(|e| {
                        let code = code_for_local_io(&e);
                        anyhow::Error::new(e)
                            .context("CREATE_TARGET_FILE_ERR")
                            .attach(code)
                    })?;
                let mut writer = HashingWriter::new(
                    BufWriter::with_capacity(256 * 1024, &mut base_file),
                    Expected::default(),
                    false,
                    cancelled,
                )
                .with_progress(|written| job_reporter.bytes(written as usize));
                copy_into(&mut *base_input, &mut writer)
                    .map_err(|f| write_failure(f, &base_path))?;
                let (buffered, base) = writer.finish().map_err(|f| write_failure(f, &base_path))?;
                let base_len = base.bytes;
                drop(buffered);
                base_file
                    .rewind()
                    .context("OPEN_TARGET_ERR")
                    .attach(FILE_IO_FAILED)?;
                Ok((base_file, base_len))
            })
            .await;
            let (base_file, base_len) = match base_res {
                Ok(pair) => {
                    if let Some(attempt) = base_attempt {
                        attempt.finish(true).await?;
                    }
                    pair
                }
                Err(err) => {
                    if let Some(attempt) = base_attempt {
                        attempt.finish(false).await?;
                    }
                    return Err(fail_parts(err, &base_parts_insight));
                }
            };

            // the diff request starts only once the base is ready
            let max_retries = super::download::CURRENT
                .try_with(|c| c.session.max_retries)
                .ok();
            let diff_parts = diff.part_count();
            if diff_parts > 0 && max_retries.is_some_and(|n| args.initial_used > n) {
                return Err(anyhow::anyhow!("part retry budget exhausted").into());
            }
            let mut part_used = vec![args.initial_used; diff_parts];
            let mut first_attempt = true;
            loop {
                if first_attempt {
                    reporter.segment();
                    first_attempt = false;
                } else {
                    reporter.reset();
                }
                let (diff_input, parts, diff_attempt) =
                    open_input_with_budget(&diff, part_used.clone()).await?;
                let mut old_handle = base_file.try_clone().map_err(|e| {
                    let code = code_for_local_io(&e);
                    anyhow::Error::new(e)
                        .context("OPEN_TARGET_ERR")
                        .attach(code)
                })?;
                let (job_args, job_target, job_reporter) =
                    (args.clone(), target.clone(), reporter.clone());
                let patch_res = run_blocking(&target, move |cancelled| {
                    old_handle
                        .rewind()
                        .context("OPEN_TARGET_ERR")
                        .attach(FILE_IO_FAILED)?;
                    write_patched(
                        &mut old_handle,
                        base_len,
                        diff_input,
                        diff_size,
                        &job_args,
                        &job_target,
                        &job_reporter,
                        cancelled,
                    )
                })
                .await;
                match patch_res {
                    Ok(()) => {
                        if let Some(attempt) = diff_attempt {
                            attempt.finish(true).await?;
                        }
                        drop(base_file);
                        drop(base);
                        break diff_size;
                    }
                    Err(err) => {
                        let outcome = match diff_attempt {
                            Some(attempt) => Some(attempt.finish(false).await?),
                            None => None,
                        };
                        let ta_err = fail_parts(err, &parts);
                        if !is_fatal_local_or_cancel(&ta_err.error)
                            && !is_hash_mismatch(&ta_err.error)
                            && is_short_body(&ta_err.error)
                        {
                            if let Some(outcome) = outcome {
                                if consume_attempt_retry(&mut part_used, outcome, max_retries) {
                                    tracing::warn!(
                                        "short hybrid patch body on {}, retrying diff (part_used={:?}, max={:?}): {:#}",
                                        args.target,
                                        part_used,
                                        max_retries,
                                        ta_err.error
                                    );
                                    continue;
                                }
                            }
                        }
                        drop(base_file);
                        drop(base);
                        return Err(ta_err);
                    }
                }
            }
        }
    };
    reporter.finish();
    Ok(InstallResult { bytes_transferred })
}

/// One member of a merged request, written from its slice of the shared
/// response. Streaming reads already drove `reporter` from `0` to `work_total`;
/// this writes and verifies the buffer and marks the member finished on commit.
fn install_chunk(
    args: &InstallFileArgs,
    mut input: SyncInput,
    reporter: &Reporter,
    cancelled: &dyn Fn() -> bool,
) -> Result<usize> {
    let target = PathBuf::from(&args.target);
    let noop = Reporter::new(0, crate::ipc::progress_noop());
    match &args.mode {
        InstallFileMode::Direct(..) => {
            let written = write_direct(&mut *input, args, &target, &noop, cancelled)?;
            reporter.bytes(written);
            reporter.finish();
            Ok(written)
        }
        InstallFileMode::Patch { diff_size, .. } => {
            let (mut old, old_size) = open_old(args)?;
            write_patched(
                &mut old, old_size, input, *diff_size, args, &target, &noop, cancelled,
            )?;
            reporter.bytes(*diff_size);
            reporter.finish();
            Ok(*diff_size)
        }
        InstallFileMode::HybridPatch { .. } => {
            anyhow::bail!("Hybrid patch is not supported in a merged request")
        }
    }
}

#[derive(serde::Deserialize, serde::Serialize, Clone, Debug)]
pub struct InstallMultiStreamArgs {
    pub range: String,
    pub chunks: Vec<InstallFileArgs>,
    /// Retries already consumed by this merged group.
    #[serde(default)]
    pub used_retries: u8,
}
fn chunk_span(args: &InstallFileArgs) -> (usize, usize) {
    args.mode.primary().positioned()
}

#[derive(Debug, Clone)]
struct ChunkWithPosition {
    orig_index: usize,
    position: usize,
    args: InstallFileArgs,
}

/// Members written while the shared response keeps being read.
const CHUNKS_IN_FLIGHT: usize = 4;

/// Minimum scaled progress advance before emitting an intermediate streaming
/// snapshot when the time throttle has not elapsed yet.
const MERGED_PROGRESS_BYTES: u64 = 16 * 1024;
const MERGED_PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

fn build_chunk_reporters(chunks: &[ChunkWithPosition], notify: &ProgressNotify) -> Vec<Reporter> {
    chunks
        .iter()
        .map(|chunk| {
            let notify = notify.clone();
            let orig_index = chunk.orig_index as u32;
            let chunk_notify = progress_notify(move |p| match p {
                Progress::File(mut file) => {
                    file.index = orig_index;
                    notify(Progress::File(file));
                }
                p => notify(p),
            });
            Reporter::new(work_total(&chunk.args), chunk_notify)
        })
        .collect()
}

async fn read_chunk_with_progress<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    wire_len: usize,
    work_total: u64,
    reporter: &Reporter,
) -> anyhow::Result<Vec<u8>> {
    let mut buffer = vec![0u8; wire_len];
    let mut read = 0usize;
    let mut last_reported = 0u64;
    let mut last_emit = std::time::Instant::now();
    while read < wire_len {
        let n = reader.read(&mut buffer[read..]).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unexpected eof while reading merged chunk",
            )
            .into());
        }
        read += n;
        let scaled = ((read as u128 * work_total as u128) / (wire_len as u128)) as u64;
        if scaled > last_reported
            && (read == wire_len
                || scaled - last_reported >= MERGED_PROGRESS_BYTES
                || last_emit.elapsed() >= MERGED_PROGRESS_INTERVAL)
        {
            reporter.bytes(scaled as usize);
            last_reported = scaled;
            last_emit = std::time::Instant::now();
        }
    }
    if last_reported < work_total {
        reporter.bytes(work_total as usize);
    }
    Ok(buffer)
}

async fn run_multichunk_stream<R: tokio::io::AsyncRead + Unpin>(
    chunks: &[ChunkWithPosition],
    reporters: Vec<Reporter>,
    mut reader: R,
    insight: &InsightHandle,
) -> TAResult<Vec<Result<usize, IpcError>>> {
    let chunk_error = |err: anyhow::Error| IpcError::from_ta(&fail_with_insight(err, insight));

    #[allow(clippy::result_large_err)] // IpcError carries InsightItem across the pipe
    let mut results: Vec<Option<Result<usize, IpcError>>> = vec![None; chunks.len()];
    let mut writing: VecDeque<(usize, tokio::task::JoinHandle<Result<usize>>)> = VecDeque::new();
    #[allow(clippy::result_large_err)] // IpcError carries InsightItem across the pipe
    let joined = |job: Result<Result<usize>, tokio::task::JoinError>| {
        job.context("INSTALL_THREAD_ERR")
            .and_then(|r| r)
            .map_err(chunk_error)
    };
    let mut position = 0usize;
    for (index, (chunk, reporter)) in chunks.iter().zip(reporters).enumerate() {
        // Chunk 0 already emitted its opening segment before opening the stream
        // so the merged group shows up immediately; subsequent chunks announce
        // themselves before any gap skip or network read.
        if index > 0 {
            reporter.segment();
        }
        let wire_len = chunk_span(&chunk.args).1;
        let total = work_total(&chunk.args);
        let input: anyhow::Result<Vec<u8>> = async {
            // the stream fails a body shorter than the range, so these reads
            // end with all the bytes or with a network error
            if chunk.position > position {
                let skip = (chunk.position - position) as u64;
                tokio::io::copy(&mut (&mut reader).take(skip), &mut tokio::io::sink()).await?;
            }
            read_chunk_with_progress(&mut reader, wire_len, total, &reporter).await
        }
        .await;
        let buffer = match input {
            Ok(buffer) => buffer,
            Err(err) => {
                if index == 0 {
                    return Err(fail_with_insight(err, insight));
                }
                for (orig_index, job) in writing.drain(..) {
                    results[orig_index] = Some(joined(job.await));
                }
                let error = chunk_error(err);
                for rest in &chunks[index..] {
                    results[rest.orig_index] = Some(Err(error.clone()));
                }
                break;
            }
        };
        position = chunk.position + buffer.len();
        let decompress = !chunk.args.mode.primary().skips_decompress();
        let job_args = chunk.args.clone();
        if writing.len() >= CHUNKS_IN_FLIGHT {
            if let Some((orig_index, job)) = writing.pop_front() {
                results[orig_index] = Some(joined(job.await));
            }
        }
        writing.push_back((
            chunk.orig_index,
            spawn_job(PathBuf::from(&job_args.target), move |cancelled| {
                let input = owned_input(buffer, decompress)?;
                install_chunk(&job_args, input, &reporter, cancelled)
            }),
        ));
    }
    for (orig_index, job) in writing.drain(..) {
        results[orig_index] = Some(joined(job.await));
    }
    #[allow(clippy::result_large_err)] // IpcError carries InsightItem across the pipe
    let results = results
        .into_iter()
        .map(|slot| slot.expect("every merged chunk produces a result"))
        .collect();
    Ok(results)
}

pub async fn ipc_install_multichunk_stream(
    args: InstallMultiStreamArgs,
    notify: ProgressNotify,
) -> TAResult<MultichunkResult> {
    let (start, end) = args
        .range
        .split_once('-')
        .ok_or_else(|| anyhow::anyhow!("invalid merged range"))?;
    let start: usize = start.parse().map_err(anyhow::Error::from)?;
    let end: usize = end.parse().map_err(anyhow::Error::from)?;
    let mut chunks = args
        .chunks
        .into_iter()
        .enumerate()
        .map(|(orig_index, args)| {
            let position = chunk_span(&args)
                .0
                .checked_sub(start)
                .ok_or_else(|| anyhow::anyhow!("merged member before range start"))?;
            Ok(ChunkWithPosition {
                orig_index,
                position,
                args,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    chunks.sort_by_key(|chunk| chunk.position);
    let reporters = build_chunk_reporters(&chunks, &notify);
    if let Some(first) = reporters.first() {
        first.segment();
    }
    let allow_too_slow = super::download::CURRENT
        .try_with(|c| args.used_retries < c.session.max_retries)
        .unwrap_or(true);
    let (reader, _, insight_handle) = create_resolved_stream(
        start,
        end - start + 1,
        Some(&args.range),
        allow_too_slow,
    )
    .await?;
    let insight = Some(insight_handle.clone());
    let results = run_multichunk_stream(&chunks, reporters, reader, &insight).await?;
    let insight = insight_handle.lock().unwrap().clone();
    Ok(MultichunkResult { results, insight })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local() -> InstallFileSource {
        InstallFileSource::Local {
            offset: 0,
            size: 1,
            skip_decompress: false,
        }
    }

    fn url() -> InstallFileSource {
        InstallFileSource::Url {
            url: "http://example".into(),
            offset: 0,
            size: 1,
            skip_decompress: false,
            request_range: None,
        }
    }

    #[test]
    fn local_reads_do_not_take_a_request_slot() {
        assert!(!InstallFileMode::Direct(local()).uses_network());
        assert!(!InstallFileMode::Patch {
            source: local(),
            diff_size: 1
        }
        .uses_network());
        assert!(!InstallFileMode::HybridPatch {
            diff: local(),
            source: local(),
            diff_size: 1,
            base_size: 1,
        }
        .uses_network());
        assert!(InstallFileMode::Direct(url()).uses_network());
        assert!(InstallFileMode::Patch {
            source: url(),
            diff_size: 1
        }
        .uses_network());
        assert!(InstallFileMode::HybridPatch {
            diff: local(),
            source: url(),
            diff_size: 1,
            base_size: 1,
        }
        .uses_network());
        assert!(InstallFileMode::HybridPatch {
            diff: url(),
            source: local(),
            diff_size: 1,
            base_size: 1,
        }
        .uses_network());
    }

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kachina-install-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn xxh(bytes: &[u8]) -> String {
        let mut h = twox_hash::XxHash3_128::new();
        h.write(bytes);
        format!("{:x}", h.finish_128())
    }

    fn args_for(target: &Path, new: &[u8]) -> InstallFileArgs {
        InstallFileArgs {
            mode: InstallFileMode::Direct(local()),
            target: target.to_string_lossy().into_owned(),
            output_size: new.len() as u64,
            old: None,
            md5: None,
            xxh: Some(xxh(new)),
            clear_installer_index_mark: None,
            initial_used: 0,
        }
    }

    /// 1 MiB 伪随机旧文件，新文件把前后两半对调并插入一段新内容：打补丁时要跳着读旧文件。
    fn patch_fixture() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let old: Vec<u8> = (0..1 << 20)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect();
        let mid = old.len() / 2;
        let mut new = old[mid..].to_vec();
        new.extend_from_slice(b"inserted between the halves");
        new.extend_from_slice(&old[..mid]);
        let mut diff = std::io::Cursor::new(Vec::new());
        hdiff_sys::safe_create_single_patch(&new, &old, &mut diff, 7).unwrap();
        (old, new, diff.into_inner())
    }

    fn reporter(log: Arc<Mutex<Vec<Progress>>>) -> Reporter {
        Reporter::new(0, progress_notify(move |p| log.lock().unwrap().push(p)))
    }

    #[test]
    fn patch_output_is_verified_and_progress_reaches_the_diff_size() {
        let (old, new, diff) = patch_fixture();
        let dir = temp_dir();
        let target = dir.join("new.bin");
        let args = args_for(&target, &new);
        let log = Arc::new(Mutex::new(Vec::new()));
        let never = || false;
        write_patched(
            &mut std::io::Cursor::new(&old),
            old.len() as u64,
            std::io::Cursor::new(&diff),
            diff.len(),
            &args,
            &target,
            &reporter(log.clone()),
            &never,
        )
        .unwrap();
        assert!(std::fs::read(&target).unwrap() == new);
        let last_done = log.lock().unwrap().iter().rev().find_map(|p| match p {
            Progress::File(f) => Some(f.completed),
            _ => None,
        });
        assert_eq!(last_done, Some(diff.len() as u64));

        // 期望 hash 不符时报 HASH_MISMATCH
        let wrong = InstallFileArgs {
            xxh: Some("0".into()),
            ..args
        };
        let err = write_patched(
            &mut std::io::Cursor::new(&old),
            old.len() as u64,
            std::io::Cursor::new(&diff),
            diff.len(),
            &wrong,
            &target,
            &reporter(Arc::new(Mutex::new(Vec::new()))),
            &never,
        )
        .unwrap_err();
        assert!(matches!(
            crate::utils::code::extract(&err),
            crate::utils::code::Extracted::Coded(c) if c.code == HASH_MISMATCH
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A staged file changed between the write and the read back fails the
    /// write as `HASH_MISMATCH`, though the bytes handed in match the
    /// expected hash.
    #[test]
    fn file_changed_before_the_read_back_is_a_hash_mismatch() {
        let data = crate::verified_write::testing::bytes(600 * 1024);
        let dir = temp_dir();
        let target = dir.join("out.bin");
        let mut input = crate::verified_write::testing::TamperAtEnd::new(data.clone(), &target);
        let never = || false;
        let err = write_direct(
            &mut input,
            &args_for(&target, &data),
            &target,
            &reporter(Arc::new(Mutex::new(Vec::new()))),
            &never,
        )
        .unwrap_err();
        assert!(matches!(extract(&err), Extracted::Coded(c) if c.code == HASH_MISMATCH));
        assert!(altered_after_write(&err));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file that read back differently is retried as `HASH_MISMATCH`, and
    /// no request that delivered its bytes is blamed, sliced or not; a
    /// request that delivered wrong bytes still is.
    #[test]
    fn altered_read_back_is_not_recorded_on_the_request() {
        let insight = || {
            Arc::new(Mutex::new(InsightItem {
                url: "http://x/f".into(),
                ttfb: 0,
                time: 0,
                size: 0,
                error: None,
                range: Vec::new(),
                mode: None,
            }))
        };
        let altered = || {
            write_failure(
                Failure::Altered {
                    written: "4 bytes aa".into(),
                    read: "4 bytes bb".into(),
                },
                Path::new("x.bin"),
            )
        };
        let wrong = || {
            write_failure(
                Failure::Hash {
                    expected: "a".into(),
                    actual: "b".into(),
                },
                Path::new("x.bin"),
            )
        };
        assert!(matches!(extract(&altered()), Extracted::Coded(c) if c.code == HASH_MISMATCH));
        let failed = fail_with_insight(altered(), &Some(insight()));
        assert!(failed.insight.is_some_and(|i| i.error.is_none()));
        let failed = fail_with_insight(wrong(), &Some(insight()));
        assert_eq!(
            failed.insight.and_then(|i| i.error).as_deref(),
            Some(HASH_MISMATCH)
        );

        let parts = SlicedParts {
            insights: Arc::new(Mutex::new(vec![
                super::super::download::DeliveredInsight {
                    start: 0,
                    end: 2,
                    insight: insight(),
                },
                super::super::download::DeliveredInsight {
                    start: 2,
                    end: 4,
                    insight: insight(),
                },
            ])),
        };
        let blamed = |parts: &SlicedParts| -> Vec<Option<String>> {
            let insights = parts.insights.lock().unwrap();
            insights
                .iter()
                .map(|seg| seg.insight.lock().unwrap().error.clone())
                .collect()
        };
        parts.blame(&altered());
        assert_eq!(blamed(&parts), [None, None]);
        parts.blame(&wrong());
        assert_eq!(
            blamed(&parts),
            [
                Some(HASH_MISMATCH.to_string()),
                Some(HASH_MISMATCH.to_string())
            ]
        );
    }

    #[test]
    fn patch_returns_the_diff_reader_error() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "diff stream reset",
                ))
            }
        }
        let (old, new, diff) = patch_fixture();
        let dir = temp_dir();
        let target = dir.join("new.bin");
        let never = || false;
        let reader = Read::chain(std::io::Cursor::new(&diff[..diff.len() / 2]), Broken);
        let err = write_patched(
            &mut std::io::Cursor::new(&old),
            old.len() as u64,
            reader,
            diff.len(),
            &args_for(&target, &new),
            &target,
            &reporter(Arc::new(Mutex::new(Vec::new()))),
            &never,
        )
        .unwrap_err();
        let io = err
            .chain()
            .find_map(|e| e.downcast_ref::<std::io::Error>())
            .expect("io error in chain");
        assert_eq!(io.kind(), std::io::ErrorKind::ConnectionReset);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelled_patch_reports_cancel() {
        let (old, new, diff) = patch_fixture();
        let dir = temp_dir();
        let target = dir.join("new.bin");
        let cancelled = || true;
        let err = write_patched(
            &mut std::io::Cursor::new(&old),
            old.len() as u64,
            std::io::Cursor::new(&diff),
            diff.len(),
            &args_for(&target, &new),
            &target,
            &reporter(Arc::new(Mutex::new(Vec::new()))),
            &cancelled,
        )
        .unwrap_err();
        assert!(matches!(
            crate::utils::code::extract(&err),
            crate::utils::code::Extracted::Cancelled
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compressed_direct_write_clears_the_layout_header() {
        let mut image: Vec<u8> = (0..8192u32).map(|i| (i % 249) as u8).collect();
        image[0x4E..0x4E + 18].copy_from_slice(crate::pack_format::LAYOUT_MARKER);
        image[0x4E + 18..0x4E + 38].fill(0x5A);
        let mut cleared = image.clone();
        crate::pack_format::clear_layout(&mut cleared);
        let packed = zstd::encode_all(&image[..], 3).unwrap();

        let dir = temp_dir();
        let target = dir.join("sub").join("updater.exe");
        let args = InstallFileArgs {
            clear_installer_index_mark: Some(true),
            ..args_for(&target, &cleared)
        };
        let never = || false;
        let mut input = owned_input(packed, true).unwrap();
        let written = write_direct(
            &mut *input,
            &args,
            &target,
            &reporter(Arc::new(Mutex::new(Vec::new()))),
            &never,
        )
        .unwrap();
        assert_eq!(written, cleared.len());
        assert_eq!(std::fs::read(&target).unwrap(), cleared);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The decoder keeps a failed read of its source apart from data it cannot
    /// decode: a network failure under it stays that failure, undecodable data
    /// is `HASH_MISMATCH`.
    #[test]
    fn decoder_tells_source_failures_from_bad_data() {
        use crate::utils::net_failure::find;
        struct Stalled;
        impl Read for Stalled {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other(ClassifiedNetworkError {
                    failure: NetFailure::stalled(),
                    original_error: "stalled".into(),
                    url: "http://x/f".into(),
                }))
            }
        }
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let packed = zstd::encode_all(&data[..], 3).unwrap();
        let half = packed[..packed.len() / 2].to_vec();
        let dir = temp_dir();
        let target = dir.join("out.bin");
        let args = args_for(&target, &data);
        let never = || false;
        let fail = |mut input: SyncInput| {
            let log = Arc::new(Mutex::new(Vec::new()));
            write_direct(&mut *input, &args, &target, &reporter(log), &never).unwrap_err()
        };

        let garbage = packed.iter().map(|b| b ^ 0xff).collect();
        let bad = fail(owned_input(garbage, true).unwrap());
        assert!(matches!(extract(&bad), Extracted::Coded(c) if c.code == HASH_MISMATCH));
        assert!(bad.chain().any(|e| e
            .downcast_ref::<Undecodable>()
            .is_some_and(|u| u.before.is_some())));

        let cut = std::io::BufReader::new(Read::chain(std::io::Cursor::new(half), Stalled));
        let network = fail(decoded(cut, true, None).unwrap());
        assert_eq!(
            find(network.as_ref()).map(|f| f.tag),
            Some("NET_STALLED".into())
        );
        assert!(!matches!(extract(&network), Extracted::Coded(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A whole-file download whose response declares no length and ends in
    /// the middle of the frame is a short body, on the code and the insight.
    #[tokio::test]
    async fn whole_file_cut_off_without_a_length_is_a_short_body() {
        use crate::utils::net_failure::find;
        use tokio::io::AsyncWriteExt;
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let packed = zstd::encode_all(&data[..], 3).unwrap();
        let half = packed[..packed.len() / 2].to_vec();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/f", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(socket.read_u8().await.unwrap());
            }
            let chunk = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
                half.len()
            );
            socket.write_all(chunk.as_bytes()).await.unwrap();
            socket.write_all(&half).await.unwrap();
            socket.write_all(b"\r\n0\r\n\r\n").await.unwrap();
        });
        let dir = temp_dir();
        let target = dir.join("out.bin");
        let id = uuid::Uuid::new_v4().to_string();
        super::super::download::begin(super::super::download::Config {
            id: id.clone(),
            concurrency: 2,
            dl_dir: dir.to_string_lossy().into_owned(),
            prefetch_bytes: 0,
            slow_speed_bytes: crate::session::download_plan::DEFAULT_SLOW_SPEED_BYTES,
            max_retries: 0,
        });
        let ctx = super::super::download::context(
            &super::super::download::Job {
                session: id.clone(),
                large: false,
            },
            true,
        )
        .unwrap();
        let args = InstallFileArgs {
            mode: InstallFileMode::Direct(InstallFileSource::Url {
                url,
                offset: 0,
                size: 0,
                skip_decompress: false,
                request_range: None,
            }),
            ..args_for(&target, &data)
        };
        let err = super::super::download::CURRENT
            .scope(ctx.clone(), ipc_install_file(args, crate::ipc::progress_noop()))
            .await
            .unwrap_err();
        super::super::download::finish(&ctx);
        super::super::download::end(&id);
        server.await.unwrap();
        assert_eq!(
            find(err.error.as_ref()).map(|f| f.tag),
            Some("NET_SHORT_BODY".into())
        );
        assert!(!is_hash_mismatch(&err.error));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn multichunk_stream_reports_streaming_progress_and_preserves_original_indices() {
        use tokio::io::AsyncWriteExt;

        let dir = temp_dir();
        // Two chunks with incompressible data whose input order is reversed relative to stream position.
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut random_bytes = |len: usize| -> Vec<u8> {
            (0..len)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect()
        };
        let data_first = random_bytes(64 * 1024);
        let data_second = random_bytes(48 * 1024);
        let packed_first = zstd::encode_all(&data_first[..], 3).unwrap();
        let packed_second = zstd::encode_all(&data_second[..], 3).unwrap();
        let gap = vec![0xAAu8; 64];

        let target_a = dir.join("later_in_stream.bin");
        let target_b = dir.join("earlier_in_stream.bin");
        let pos_b = 100usize;
        let pos_a = pos_b + packed_first.len() + gap.len();

        let make_args = |target: &Path, data: &[u8], offset: usize, wire_len: usize| InstallFileArgs {
            mode: InstallFileMode::Direct(InstallFileSource::Sliced {
                parts: vec![(offset as u64, wire_len as u64)],
                skip_decompress: false,
            }),
            ..args_for(target, data)
        };

        // orig_index 0 is at pos_a (later in stream), orig_index 1 is at pos_b (earlier in stream)
        let mut chunks = vec![
            ChunkWithPosition {
                orig_index: 0,
                position: pos_a - pos_b,
                args: make_args(&target_a, &data_second, pos_a, packed_second.len()),
            },
            ChunkWithPosition {
                orig_index: 1,
                position: 0,
                args: make_args(&target_b, &data_first, pos_b, packed_first.len()),
            },
        ];
        chunks.sort_by_key(|c| c.position);

        let log = Arc::new(Mutex::new(Vec::new()));
        let notify = {
            let log = log.clone();
            progress_notify(move |p| log.lock().unwrap().push(p))
        };
        let reporters = build_chunk_reporters(&chunks, &notify);
        reporters[0].segment();

        let (mut writer, reader) = tokio::io::duplex(4096);
        let feed_first = packed_first.clone();
        let feed_second = packed_second.clone();
        let producer = tokio::spawn(async move {
            // Drip-feed in 4 KiB pieces so multiple intermediate streaming snapshots are emitted.
            for piece in feed_first.chunks(4096) {
                writer.write_all(piece).await.unwrap();
                tokio::task::yield_now().await;
            }
            writer.write_all(&gap).await.unwrap();
            for piece in feed_second.chunks(4096) {
                writer.write_all(piece).await.unwrap();
                tokio::task::yield_now().await;
            }
            writer.shutdown().await.unwrap();
        });

        let results = run_multichunk_stream(&chunks, reporters, reader, &None)
            .await
            .unwrap();
        producer.await.unwrap();

        // Results must stay in original caller order: [0] = data_second, [1] = data_first.
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].as_ref().copied().unwrap(), data_second.len());
        assert_eq!(results[1].as_ref().copied().unwrap(), data_first.len());
        assert_eq!(std::fs::read(&target_a).unwrap(), data_second);
        assert_eq!(std::fs::read(&target_b).unwrap(), data_first);

        let snaps: Vec<_> = log
            .lock()
            .unwrap()
            .iter()
            .filter_map(|p| match p {
                Progress::File(f) => Some(f.clone()),
                _ => None,
            })
            .collect();

        // Streamed chunk at position 0 had orig_index == 1 and emitted intermediate progress < total.
        let idx1: Vec<_> = snaps.iter().filter(|f| f.index == 1).collect();
        let idx0: Vec<_> = snaps.iter().filter(|f| f.index == 0).collect();
        assert!(
            idx1.iter()
                .any(|f| !f.finished && f.completed > 0 && f.completed < data_first.len() as u64),
            "expected intermediate streaming snapshot for chunk orig_index=1, got {idx1:?}"
        );
        for (series, expected_total) in [
            (&idx1, data_first.len() as u64),
            (&idx0, data_second.len() as u64),
        ] {
            let mut prev = 0u64;
            for f in series {
                assert!(f.completed >= prev, "progress regressed: {f:?}");
                assert!(
                    f.completed <= expected_total,
                    "progress exceeded work_total: {f:?}"
                );
                assert_eq!(f.work_total, expected_total);
                prev = f.completed;
            }
            let last = series.last().unwrap();
            assert!(last.finished);
            assert_eq!(last.completed, expected_total);
            assert_eq!(last.processed, expected_total);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_failure_attaches_local_code_and_patch_preserves_network_error() {
        use crate::utils::code::{DISK_FULL, FILE_IO_FAILED};
        use crate::utils::net_failure::find;

        let full = write_failure(
            Failure::Write(std::io::Error::from(std::io::ErrorKind::StorageFull)),
            Path::new("staged.bin"),
        );
        assert!(matches!(extract(&full), Extracted::Coded(c) if c.code == DISK_FULL));
        assert!(is_fatal_local_or_cancel(&full));

        let read_back = write_failure(
            Failure::ReadBack(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "denied",
            )),
            Path::new("staged.bin"),
        );
        assert!(is_fatal_local_or_cancel(&read_back));

        // Network failure in write_patched must NOT be misclassified as FILE_IO_FAILED.
        struct NetFail;
        impl Read for NetFail {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other(ClassifiedNetworkError {
                    failure: NetFailure::stalled(),
                    original_error: "stalled".into(),
                    url: "http://x/p".into(),
                }))
            }
        }
        let (old, new, diff) = patch_fixture();
        let dir = temp_dir();
        let target = dir.join("patched.bin");
        let never = || false;
        let reader = Read::chain(std::io::Cursor::new(&diff[..diff.len() / 2]), NetFail);
        let net_err = write_patched(
            &mut std::io::Cursor::new(&old),
            old.len() as u64,
            reader,
            diff.len(),
            &args_for(&target, &new),
            &target,
            &reporter(Arc::new(Mutex::new(Vec::new()))),
            &never,
        )
        .unwrap_err();
        assert_eq!(find(net_err.as_ref()).map(|f| f.tag), Some("NET_STALLED".into()));
        assert!(!matches!(extract(&net_err), Extracted::Coded(c) if c.code == FILE_IO_FAILED));
        assert!(!is_fatal_local_or_cancel(&net_err));

        // Local I/O failure inside write_patched (e.g. old reader returning StorageFull) gets DISK_FULL.
        struct FullOld;
        impl Read for FullOld {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from(std::io::ErrorKind::StorageFull))
            }
        }
        impl Seek for FullOld {
            fn seek(&mut self, _: std::io::SeekFrom) -> std::io::Result<u64> {
                Ok(0)
            }
        }
        let local_err = write_patched(
            &mut FullOld,
            old.len() as u64,
            std::io::Cursor::new(&diff),
            diff.len(),
            &args_for(&target, &new),
            &target,
            &reporter(Arc::new(Mutex::new(Vec::new()))),
            &never,
        )
        .unwrap_err();
        assert!(matches!(extract(&local_err), Extracted::Coded(c) if c.code == DISK_FULL));
        assert!(is_fatal_local_or_cancel(&local_err));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn local_staged_create_failure_fails_immediately_without_redownloading() {
        use tokio::io::AsyncWriteExt;

        let data = b"hello local io failure".to_vec();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/f", listener.local_addr().unwrap());
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let body_srv = data.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let body = body_srv.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    while !head.ends_with(b"\r\n\r\n") {
                        if let Ok(b) = socket.read_u8().await {
                            head.push(b);
                        } else {
                            return;
                        }
                    }
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });

        let dir = temp_dir();
        // Make parent a regular file so create_staged_file_blocking fails with a local I/O error.
        let blocker = dir.join("not-a-dir");
        std::fs::write(&blocker, b"x").unwrap();
        let target = blocker.join("out.bin");

        let id = uuid::Uuid::new_v4().to_string();
        super::super::download::begin(super::super::download::Config {
            id: id.clone(),
            concurrency: 2,
            dl_dir: dir.to_string_lossy().into_owned(),
            prefetch_bytes: 0,
            slow_speed_bytes: crate::session::download_plan::DEFAULT_SLOW_SPEED_BYTES,
            max_retries: 2,
        });
        let ctx = super::super::download::context(
            &super::super::download::Job {
                session: id.clone(),
                large: false,
            },
            true,
        )
        .unwrap();
        let args = InstallFileArgs {
            mode: InstallFileMode::Direct(InstallFileSource::Url {
                url,
                offset: 0,
                size: 0,
                skip_decompress: true,
                request_range: None,
            }),
            ..args_for(&target, &data)
        };
        let snaps = Arc::new(std::sync::Mutex::new(Vec::<
            crate::ipc::file_progress::Snapshot,
        >::new()));
        let snaps_cb = snaps.clone();
        let notify = crate::ipc::progress_notify(move |p| {
            if let crate::ipc::Progress::File(snap) = p {
                snaps_cb.lock().unwrap().push(snap);
            }
        });
        let err = super::super::download::CURRENT
            .scope(ctx.clone(), ipc_install_file(args, notify))
            .await
            .unwrap_err();
        super::super::download::finish(&ctx);
        super::super::download::end(&id);
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(is_fatal_local_or_cancel(&err.error));
        let snaps = snaps.lock().unwrap();
        assert_eq!(
            snaps.len(),
            1,
            "local staged I/O failure must emit exactly one attempt snapshot with no retry reset, snaps={snaps:?}"
        );
        assert!(!snaps[0].finished);
        assert_eq!(snaps[0].completed, 0);
        assert_eq!(snaps[0].processed, 0);
        assert!(
            hits.load(Ordering::SeqCst) <= 1,
            "local staged I/O failure must not trigger whole-file retries, hits={}",
            hits.load(Ordering::SeqCst)
        );
    }
}
