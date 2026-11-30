//! 下载会话的请求预算、取消和范围解析。数据与暂存文件留在执行安装的进程中。

use bytes::Buf;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, LazyLock, Mutex,
    },
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    pub id: String,
    pub concurrency: usize,
    pub dl_dir: String,
    pub prefetch_bytes: usize,
    pub slow_speed_bytes: u64,
    pub max_retries: u8,
    pub total_parts: usize,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    pub session: String,
    pub large: bool,
    pub part_delta: i32,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Resolve {
    pub id: String,
    pub offset: u64,
    pub len: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reply {
    pub id: String,
    pub url: Result<String, String>,
}

/// Minimum size or body wait duration for a completed part to contribute to
/// the session's median single-stream reference speed.
pub const COMPLETED_PART_MIN_BYTES: u64 = 1024 * 1024;
pub const COMPLETED_PART_MIN_WAIT: Duration = Duration::from_secs(2);

pub struct ActiveStream {
    bytes: AtomicU64,
    net_wait_ms: AtomicU64,
}

impl ActiveStream {
    pub fn update(&self, bytes: u64, net_wait: Duration) {
        self.bytes.store(bytes, Ordering::Relaxed);
        self.net_wait_ms.store(
            u64::try_from(net_wait.as_millis()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }
}

pub struct ActiveStreamGuard {
    session: Arc<Session>,
    stats: Arc<ActiveStream>,
}

impl ActiveStreamGuard {
    pub fn stats(&self) -> &ActiveStream {
        &self.stats
    }

    pub fn session(&self) -> &Arc<Session> {
        &self.session
    }
}

impl Drop for ActiveStreamGuard {
    fn drop(&mut self) {
        let mut active = self.session.active_streams.lock().unwrap();
        if let Some(pos) = active.iter().position(|s| Arc::ptr_eq(s, &self.stats)) {
            active.swap_remove(pos);
        }
    }
}

pub struct Session {
    pub cancel: CancellationToken,
    pub disk: Arc<Semaphore>,
    pub dl_dir: String,
    pub slow_speed_bytes: u64,
    pub max_retries: u8,
    unfinished_parts: AtomicUsize,
    active_streams: Mutex<Vec<Arc<ActiveStream>>>,
    completed_speeds: Mutex<Vec<u64>>,
    large: Arc<Semaphore>,
    small: Arc<Semaphore>,
    first: [AtomicUsize; 2],
    ready: tokio::sync::Notify,
}

impl Session {
    pub fn register_active_stream(self: &Arc<Self>) -> ActiveStreamGuard {
        let stats = Arc::new(ActiveStream {
            bytes: AtomicU64::new(0),
            net_wait_ms: AtomicU64::new(0),
        });
        self.active_streams.lock().unwrap().push(stats.clone());
        ActiveStreamGuard {
            session: self.clone(),
            stats,
        }
    }

    pub fn record_completed_part(&self, bytes: u64, net_wait: Duration, wall_elapsed: Duration) {
        if bytes < COMPLETED_PART_MIN_BYTES && net_wait < COMPLETED_PART_MIN_WAIT {
            return;
        }
        let secs = if !net_wait.is_zero() {
            net_wait.as_secs_f64()
        } else {
            wall_elapsed.max(Duration::from_millis(1)).as_secs_f64()
        };
        let bps = (bytes as f64 / secs).round() as u64;
        let mut speeds = self.completed_speeds.lock().unwrap();
        let pos = speeds.partition_point(|&v| v < bps);
        speeds.insert(pos, bps);
    }

    /// Reference speed `ref` (bytes/sec): max of active body-phase fair share
    /// and median completed single-stream speed.
    pub fn reference_speed(&self) -> f64 {
        let fair_share = {
            let active = self.active_streams.lock().unwrap();
            if active.is_empty() {
                0.0
            } else {
                let sum: f64 = active
                    .iter()
                    .map(|s| {
                        let bytes = s.bytes.load(Ordering::Relaxed);
                        let wait_ms = s.net_wait_ms.load(Ordering::Relaxed);
                        let secs = (wait_ms as f64 / 1000.0).max(1.0);
                        bytes as f64 / secs
                    })
                    .sum();
                sum / active.len() as f64
            }
        };
        let median = {
            let speeds = self.completed_speeds.lock().unwrap();
            if speeds.is_empty() {
                0.0
            } else {
                let n = speeds.len();
                if n % 2 == 1 {
                    speeds[n / 2] as f64
                } else {
                    (speeds[n / 2 - 1] as f64 + speeds[n / 2] as f64) / 2.0
                }
            }
        };
        fair_share.max(median)
    }

    pub fn unfinished_parts(&self) -> usize {
        self.unfinished_parts.load(Ordering::Relaxed)
    }

    pub fn mark_part_completed(&self) {
        let _ = self
            .unfinished_parts
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                Some(v.saturating_sub(1))
            });
    }

    pub fn restore_unfinished_parts(&self, n: usize) {
        if n > 0 {
            self.unfinished_parts.fetch_add(n, Ordering::Relaxed);
        }
    }

    pub fn adjust_unfinished_parts(&self, delta: i32) {
        if delta > 0 {
            self.unfinished_parts
                .fetch_add(delta as usize, Ordering::Relaxed);
        } else if delta < 0 {
            let sub = delta.unsigned_abs() as usize;
            let _ = self
                .unfinished_parts
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                    Some(v.saturating_sub(sub))
                });
        }
    }
}

#[derive(Clone)]
pub struct Context {
    pub session: Arc<Session>,
    pub large: bool,
    pub stop: CancellationToken,
    first: Arc<AtomicBool>,
    pub insights: Arc<Mutex<Vec<Arc<Mutex<crate::dfs::InsightItem>>>>>,
}

type Waiters = HashMap<String, oneshot::Sender<Result<String, String>>>;
static SESSIONS: LazyLock<Mutex<HashMap<String, Arc<Session>>>> = LazyLock::new(Default::default);
static WAITERS: LazyLock<Mutex<Waiters>> = LazyLock::new(Default::default);
tokio::task_local! {
    pub static CURRENT: Context;
    pub static RESOLVER: mpsc::UnboundedSender<(Resolve, bool)>;
}

pub fn limits(n: usize) -> (usize, usize) {
    let n = n.clamp(1, 16);
    if n == 1 {
        (1, 1)
    } else {
        let large = (5 * n / 16).clamp(1, n - 1);
        (large, n - large)
    }
}

pub fn begin(config: Config) {
    let (large, small) = limits(config.concurrency);
    let large = Arc::new(Semaphore::new(large));
    let small = if config.concurrency == 1 {
        large.clone()
    } else {
        Arc::new(Semaphore::new(small))
    };
    SESSIONS.lock().unwrap().insert(
        config.id,
        Arc::new(Session {
            cancel: CancellationToken::new(),
            disk: Arc::new(Semaphore::new(config.prefetch_bytes.min(256 * 1024 * 1024))),
            dl_dir: config.dl_dir,
            slow_speed_bytes: config.slow_speed_bytes,
            max_retries: config.max_retries,
            unfinished_parts: AtomicUsize::new(config.total_parts),
            active_streams: Mutex::new(Vec::new()),
            completed_speeds: Mutex::new(Vec::new()),
            large,
            small,
            first: Default::default(),
            ready: Default::default(),
        }),
    );
}
pub fn cancel(id: &str) {
    if let Some(session) = SESSIONS.lock().unwrap().get(id) {
        session.cancel.cancel();
    }
}
pub fn end(id: &str) {
    SESSIONS.lock().unwrap().remove(id);
}
#[cfg(test)]
pub(crate) fn session_unfinished_parts(id: &str) -> Option<usize> {
    SESSIONS
        .lock()
        .unwrap()
        .get(id)
        .map(|s| s.unfinished_parts())
}
pub fn context(job: &Job, network: bool) -> anyhow::Result<Context> {
    let session = SESSIONS
        .lock()
        .unwrap()
        .get(&job.session)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("download session is closed"))?;
    if job.part_delta != 0 {
        session.adjust_unfinished_parts(job.part_delta);
    }
    if network {
        session.first[job.large as usize].fetch_add(1, Ordering::Relaxed);
    }
    Ok(Context {
        stop: session.cancel.child_token(),
        session,
        large: job.large,
        first: Arc::new(AtomicBool::new(network)),
        insights: Default::default(),
    })
}
pub fn reply(reply: Reply) {
    if let Some(tx) = WAITERS.lock().unwrap().remove(&reply.id) {
        let _ = tx.send(reply.url);
    }
}
pub async fn resolve(offset: u64, len: u64) -> anyhow::Result<String> {
    let id = uuid::Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel();
    WAITERS.lock().unwrap().insert(id.clone(), tx);
    struct Remove(String);
    impl Drop for Remove {
        fn drop(&mut self) {
            WAITERS.lock().unwrap().remove(&self.0);
        }
    }
    let _remove = Remove(id.clone());
    RESOLVER.try_with(|tx| tx.send((Resolve { id, offset, len }, false)))??;
    let cancel = CURRENT.with(|c| c.stop.clone());
    tokio::select! {
        result = rx => result?.map_err(anyhow::Error::msg),
        _ = cancel.cancelled() => Err(crate::utils::code::Cancelled.into()),
    }
}

pub async fn request() -> anyhow::Result<Option<OwnedSemaphorePermit>> {
    let Ok(ctx) = CURRENT.try_with(Clone::clone) else {
        return Ok(None);
    };
    let sem = if ctx.large {
        &ctx.session.large
    } else {
        &ctx.session.small
    };
    let first = ctx.first.swap(false, Ordering::Relaxed);
    if !first {
        loop {
            let ready = ctx.session.ready.notified();
            if ctx.session.first[ctx.large as usize].load(Ordering::Relaxed) == 0 {
                break;
            }
            tokio::select! { _ = ready => {}, _ = ctx.stop.cancelled() => return Err(crate::utils::code::Cancelled.into()) }
        }
    }
    let result = tokio::select! {
        _ = ctx.stop.cancelled() => Err(crate::utils::code::Cancelled.into()),
        permit = sem.clone().acquire_owned() => Ok(Some(permit?)),
    };
    if first {
        ctx.session.first[ctx.large as usize].fetch_sub(1, Ordering::Relaxed);
        ctx.session.ready.notify_waiters();
    }
    result
}

/// 在连接等待和读取期间响应取消；调用者仍须等待解码、补丁与写入任务结束。
pub async fn cancellable<F: std::future::Future>(future: F) -> anyhow::Result<F::Output> {
    let Ok(cancel) = CURRENT.try_with(|c| c.stop.clone()) else {
        return Ok(future.await);
    };
    tokio::select! {
        _ = cancel.cancelled() => Err(crate::utils::code::Cancelled.into()),
        result = future => Ok(result),
    }
}

fn spawn_with_context<F: std::future::Future + Send + 'static>(
    ctx: Context,
    future: F,
) -> tokio::task::JoinHandle<F::Output>
where
    F::Output: Send + 'static,
{
    let resolver = RESOLVER.try_with(Clone::clone).ok();
    let meter = super::network::CURRENT.try_with(Clone::clone).ok();
    tokio::spawn(async move {
        CURRENT
            .scope(ctx, async move {
                match (resolver, meter) {
                    (Some(r), Some(m)) => {
                        RESOLVER
                            .scope(r, super::network::CURRENT.scope(m, future))
                            .await
                    }
                    (Some(r), None) => RESOLVER.scope(r, future).await,
                    (None, Some(m)) => super::network::CURRENT.scope(m, future).await,
                    (None, None) => future.await,
                }
            })
            .await
    })
}

pub fn spawn<F: std::future::Future + Send + 'static>(
    future: F,
) -> tokio::task::JoinHandle<F::Output>
where
    F::Output: Send + 'static,
{
    let ctx = CURRENT.with(Clone::clone);
    spawn_with_context(ctx, future)
}

pub fn mark_job_part_completed() {
    let _ = CURRENT.try_with(|ctx| {
        ctx.session.mark_part_completed();
    });
}

pub fn finish(ctx: &Context) {
    ctx.stop.cancel();
    if ctx.first.swap(false, Ordering::Relaxed) {
        ctx.session.first[ctx.large as usize].fetch_sub(1, Ordering::Relaxed);
        ctx.session.ready.notify_waiters();
    }
}

struct PartFile {
    file: super::install_file::TemporaryFile,
    _space: OwnedSemaphorePermit,
    insight: Arc<Mutex<crate::dfs::InsightItem>>,
}

#[derive(Debug, Clone)]
pub(super) struct SharedError(pub(super) Arc<anyhow::Error>);
impl std::fmt::Display for SharedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}
impl std::error::Error for SharedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref().as_ref())
    }
}

/// One HTTP request's delivered byte range `[start, end)` in the logical stream.
/// Tracking per-request intervals ensures that a part resumed mid-stream blames
/// the exact request(s) that delivered the suspect bytes.
#[derive(Clone)]
pub(super) struct DeliveredInsight {
    pub start: u64,
    pub end: u64,
    pub insight: Arc<Mutex<crate::dfs::InsightItem>>,
}

pub(super) type PartInsights = Arc<Mutex<Vec<DeliveredInsight>>>;

type PartReader = Box<dyn tokio::io::AsyncRead + Unpin + Send>;

#[derive(Clone, Debug)]
pub(super) enum StreamSpec {
    Sliced(Vec<(u64, u64)>),
    Url {
        url: String,
        offset: usize,
        size: usize,
        request_range: Option<String>,
    },
}

impl StreamSpec {
    pub(super) fn part_count(&self) -> usize {
        match self {
            Self::Sliced(parts) => parts.len(),
            Self::Url { .. } => 1,
        }
    }

    fn part_starts(&self) -> Vec<u64> {
        match self {
            Self::Sliced(parts) => {
                let mut starts = Vec::with_capacity(parts.len());
                let mut pos = 0u64;
                for &(_, len) in parts {
                    starts.push(pos);
                    pos += len;
                }
                starts
            }
            Self::Url { .. } => vec![0],
        }
    }
}

struct PartRunState {
    used: Vec<u8>,
    requested: Vec<bool>,
    download_failed: bool,
    completed_parts: usize,
}

pub(super) struct PartAttemptOutcome {
    pub download_failed: bool,
    pub requested: Vec<bool>,
    pub used: Vec<u8>,
}

pub(super) struct PartAttemptHandle {
    session: Arc<Session>,
    stop: CancellationToken,
    worker: tokio::task::JoinHandle<anyhow::Result<()>>,
    state: Arc<Mutex<PartRunState>>,
    pub unbounded: Arc<AtomicBool>,
}

impl PartAttemptHandle {
    pub(super) async fn finish(self, success: bool) -> anyhow::Result<PartAttemptOutcome> {
        if !success {
            self.stop.cancel();
        }
        let worker_res = self
            .worker
            .await
            .map_err(anyhow::Error::from)
            .and_then(|r| r);
        let (download_failed, requested, used, completed_parts) = {
            let mut g = self.state.lock().unwrap();
            let completed = std::mem::take(&mut g.completed_parts);
            (
                g.download_failed,
                g.requested.clone(),
                g.used.clone(),
                completed,
            )
        };
        if !success && completed_parts > 0 {
            self.session.restore_unfinished_parts(completed_parts);
        }
        if success {
            worker_res?;
        }
        Ok(PartAttemptOutcome {
            download_failed,
            requested,
            used,
        })
    }
}

fn is_cancelled_err(err: &anyhow::Error) -> bool {
    matches!(
        crate::utils::code::extract(err),
        crate::utils::code::Extracted::Cancelled
    )
}

/// Opens one part (either a resolved range or a direct URL) and records its
/// request in `ctx.insights`.
async fn open_part_spec(
    spec: &StreamSpec,
    index: usize,
    allow_too_slow: bool,
) -> anyhow::Result<(PartReader, u64, Arc<Mutex<crate::dfs::InsightItem>>)> {
    let opened = match spec {
        StreamSpec::Sliced(parts) => {
            let (offset, len) = parts[index];
            crate::fs::create_resolved_stream(
                usize::try_from(offset)?,
                usize::try_from(len)?,
                None,
                allow_too_slow,
            )
            .await
        }
        StreamSpec::Url {
            url,
            offset,
            size,
            request_range,
        } => {
            crate::fs::create_http_stream_with_health(
                url,
                *offset,
                *size,
                request_range.as_deref(),
                allow_too_slow,
            )
            .await
        }
    };
    match opened {
        Ok((reader, length, insight)) => {
            CURRENT.with(|ctx| ctx.insights.lock().unwrap().push(insight.clone()));
            Ok((reader, length, insight))
        }
        Err(err) => {
            if let Some(insight) = err.insight {
                CURRENT.with(|ctx| {
                    ctx.insights
                        .lock()
                        .unwrap()
                        .push(Arc::new(Mutex::new(insight)))
                });
            }
            Err(err.error)
        }
    }
}

fn local_error(error: std::io::Error) -> anyhow::Error {
    use crate::utils::code::Attach;
    let code = crate::utils::code::code_for_local_io(&error);
    anyhow::Error::new(error).attach(code)
}

async fn prefetch(
    spec: StreamSpec,
    space: OwnedSemaphorePermit,
    state: Arc<Mutex<PartRunState>>,
    index: usize,
) -> anyhow::Result<PartFile> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (dir, max_retries) = CURRENT.with(|c| (c.session.dl_dir.clone(), c.session.max_retries));
    let mut used = state.lock().unwrap().used[index];
    if used > max_retries {
        anyhow::bail!("part retry budget already exhausted");
    }
    let temp = super::install_file::TemporaryFile(
        std::path::Path::new(&dir).join(format!("{}.part", uuid::Uuid::new_v4())),
    );
    loop {
        let mut file = tokio::fs::File::create(temp.path())
            .await
            .map_err(local_error)?;
        let allow_too_slow = used < max_retries;
        let (mut reader, _, insight) = match open_part_spec(&spec, index, allow_too_slow).await {
            Ok(opened) => {
                state.lock().unwrap().requested[index] = true;
                opened
            }
            Err(err)
                if used < max_retries
                    && !is_cancelled_err(&err)
                    && !CURRENT.with(|c| c.stop.is_cancelled()) =>
            {
                used += 1;
                state.lock().unwrap().used[index] = used;
                tracing::debug!("prefetch part {index} open retry {used}/{max_retries}: {err:#}");
                continue;
            }
            Err(err) => return Err(err),
        };
        let mut buffer = vec![0; 64 * 1024];
        let outcome = loop {
            match reader.read(&mut buffer).await {
                Ok(0) => break Ok(()),
                Ok(n) => file.write_all(&buffer[..n]).await.map_err(local_error)?,
                Err(err) => break Err(anyhow::Error::from(err)),
            }
        };
        drop(reader);
        drop(file);
        match outcome {
            Ok(()) => {
                CURRENT.with(|c| c.session.mark_part_completed());
                state.lock().unwrap().completed_parts += 1;
                return Ok(PartFile {
                    file: temp,
                    _space: space,
                    insight,
                });
            }
            Err(err)
                if used < max_retries
                    && !is_cancelled_err(&err)
                    && !CURRENT.with(|c| c.stop.is_cancelled()) =>
            {
                used += 1;
                state.lock().unwrap().used[index] = used;
                tracing::debug!("prefetch part {index} read retry {used}/{max_retries}: {err:#}");
            }
            Err(err) => return Err(err),
        }
    }
}

/// Unified part-level streaming worker for multi-part `Sliced`, single-part
/// `Sliced`, and single-stream `Url` sources inside a `download::Session`.
pub(super) fn stream_parts(
    spec: StreamSpec,
    initial_used: Vec<u8>,
) -> (PartReader, PartInsights, PartAttemptHandle) {
    let part_count = spec.part_count();
    let part_starts = spec.part_starts();
    let (tx, rx) = mpsc::channel::<std::io::Result<bytes::Bytes>>(2);
    let insights: PartInsights = Arc::new(Mutex::new(Vec::new()));
    let state = Arc::new(Mutex::new(PartRunState {
        used: initial_used,
        requested: vec![false; part_count],
        download_failed: false,
        completed_parts: 0,
    }));
    let unbounded = Arc::new(AtomicBool::new(false));
    let ctx = CURRENT.with(Clone::clone);
    let attempt_stop = ctx.stop.child_token();
    let attempt_ctx = Context {
        stop: attempt_stop.clone(),
        ..ctx.clone()
    };

    let recorded = insights.clone();
    let worker_state = state.clone();
    let worker_unbounded = unbounded.clone();
    let worker = spawn_with_context(attempt_ctx, async move {
        let insights = recorded;
        let state = worker_state;
        use tokio::io::AsyncReadExt;
        let ctx = CURRENT.with(Clone::clone);
        let max_retries = ctx.session.max_retries;
        // 未开始和正在重试的切片也属于网络等待，磁盘回读不计入网络活动。
        let mut queued: Vec<_> = (0..part_count)
            .map(|_| Some(super::network::Reading::begin()))
            .collect();
        let mut pending: HashMap<usize, tokio::task::JoinHandle<anyhow::Result<PartFile>>> =
            HashMap::new();
        let mut consumer_closed = false;

        let result: anyhow::Result<()> = async {
            for index in 0..part_count {
                let part = match pending.remove(&index) {
                    Some(task) => Some(task.await??),
                    None => None,
                };
                let network_pending = queued[index].take();

                if let StreamSpec::Sliced(parts) = &spec {
                    for ahead in index + 1..parts.len().min(index + 3) {
                        if pending.contains_key(&ahead) {
                            continue;
                        }
                        let (_, len) = parts[ahead];
                        if let Ok(space) = ctx
                            .session
                            .disk
                            .clone()
                            .try_acquire_many_owned(len.try_into()?)
                        {
                            let waiting = queued[ahead].take();
                            let (ahead_spec, ahead_state) = (spec.clone(), state.clone());
                            pending.insert(
                                ahead,
                                spawn(async move {
                                    let result =
                                        prefetch(ahead_spec, space, ahead_state, ahead).await;
                                    drop(waiting);
                                    result
                                }),
                            );
                        }
                    }
                }

                if let Some(part) = part {
                    let part_len = match &spec {
                        StreamSpec::Sliced(parts) => parts[index].1,
                        StreamSpec::Url { size, .. } => *size as u64,
                    };
                    insights.lock().unwrap().push(DeliveredInsight {
                        start: part_starts[index],
                        end: part_starts[index] + part_len,
                        insight: part.insight.clone(),
                    });
                    let mut reader = tokio::fs::File::open(part.file.path())
                        .await
                        .map_err(local_error)?;
                    let mut buffer = bytes::BytesMut::new();
                    loop {
                        buffer.reserve(64 * 1024);
                        let n = reader.read_buf(&mut buffer).await.map_err(local_error)?;
                        if n == 0 {
                            break;
                        }
                        let chunk = buffer.split().freeze();
                        tokio::select! {
                            _ = ctx.stop.cancelled() => return Err(crate::utils::code::Cancelled.into()),
                            sent = tx.send(Ok(chunk)) => {
                                if sent.is_err() {
                                    consumer_closed = true;
                                    return Ok(());
                                }
                            }
                        }
                    }
                    drop(reader);
                    drop(network_pending);
                    drop(part);
                    continue;
                }

                // Consuming directly from the network with 1 + N retry budget and
                // skip-resume of already delivered bytes.
                let mut used = state.lock().unwrap().used[index];
                if used > max_retries {
                    anyhow::bail!("part retry budget already exhausted");
                }
                let mut received: u64 = 0;
                // 读进同一块 BytesMut 的空闲容量再切走：不逐次清零 64 KiB，零碎的小读共享一块
                // 分配，接收方释放先前的块后 reserve 可以回收原分配。
                let mut buffer = bytes::BytesMut::new();
                'part: loop {
                    let allow_too_slow = used < max_retries;
                    let (mut reader, length, insight) =
                        match open_part_spec(&spec, index, allow_too_slow).await {
                            Ok(opened) => {
                                state.lock().unwrap().requested[index] = true;
                                opened
                            }
                            Err(err)
                                if used < max_retries
                                    && !is_cancelled_err(&err)
                                    && !ctx.stop.is_cancelled() =>
                            {
                                used += 1;
                                state.lock().unwrap().used[index] = used;
                                tracing::debug!(
                                    "part {index} open retry {used}/{max_retries}: {err:#}"
                                );
                                continue 'part;
                            }
                            Err(err) => return Err(err),
                        };
                    if matches!(spec, StreamSpec::Url { size: 0, .. }) && length == 0 {
                        worker_unbounded.store(true, Ordering::Relaxed);
                    }
                    let seg_idx = {
                        let mut g = insights.lock().unwrap();
                        let pos = part_starts[index] + received;
                        g.push(DeliveredInsight {
                            start: pos,
                            end: pos,
                            insight,
                        });
                        g.len() - 1
                    };
                    let mut to_skip = received;
                    buffer.clear();
                    loop {
                        buffer.reserve(64 * 1024);
                        match reader.read_buf(&mut buffer).await {
                            Ok(0) => {
                                if to_skip > 0 {
                                    drop(reader);
                                    buffer.clear();
                                    let err = anyhow::Error::new(
                                        crate::fs::ClassifiedNetworkError {
                                            failure: crate::utils::net_failure::NetFailure::short_body(),
                                            original_error: format!(
                                                "body ended while skipping {to_skip} remaining bytes"
                                            )
                                            .into(),
                                            url: String::new(),
                                        },
                                    );
                                    if used < max_retries && !ctx.stop.is_cancelled() {
                                        used += 1;
                                        state.lock().unwrap().used[index] = used;
                                        continue 'part;
                                    }
                                    return Err(err);
                                }
                                drop(reader);
                                break 'part;
                            }
                            Ok(_) => {
                                if to_skip > 0 {
                                    let discard = (to_skip as usize).min(buffer.len());
                                    buffer.advance(discard);
                                    to_skip -= discard as u64;
                                    if buffer.is_empty() {
                                        continue;
                                    }
                                }
                                let deliver = buffer.len() as u64;
                                received += deliver;
                                insights.lock().unwrap()[seg_idx].end =
                                    part_starts[index] + received;
                                let chunk = buffer.split().freeze();
                                tokio::select! {
                                    _ = ctx.stop.cancelled() => return Err(crate::utils::code::Cancelled.into()),
                                    sent = tx.send(Ok(chunk)) => {
                                        if sent.is_err() {
                                            consumer_closed = true;
                                            return Ok(());
                                        }
                                    }
                                }
                            }
                            Err(err) => {
                                drop(reader);
                                buffer.clear();
                                let err = anyhow::Error::from(err);
                                if used < max_retries
                                    && !is_cancelled_err(&err)
                                    && !ctx.stop.is_cancelled()
                                {
                                    used += 1;
                                    state.lock().unwrap().used[index] = used;
                                    tracing::debug!(
                                        "part {index} read retry {used}/{max_retries} (skip {received}): {err:#}"
                                    );
                                    continue 'part;
                                }
                                return Err(err);
                            }
                        }
                    }
                }
                ctx.session.mark_part_completed();
                state.lock().unwrap().completed_parts += 1;
                drop(network_pending);
            }
            Ok(())
        }
        .await;

        if result.is_err() || consumer_closed {
            ctx.stop.cancel();
        }
        for (_, task) in pending {
            let _ = task.await;
        }
        match result {
            Ok(()) => Ok(()),
            Err(err) => {
                if !is_cancelled_err(&err) {
                    state.lock().unwrap().download_failed = true;
                }
                let error = SharedError(Arc::new(err));
                let _ = tx.send(Err(std::io::Error::other(error.clone()))).await;
                Err(error.into())
            }
        }
    });

    let stream = futures::stream::unfold(rx, |mut rx| async {
        rx.recv().await.map(|item| (item, rx))
    });
    let handle = PartAttemptHandle {
        session: ctx.session,
        stop: attempt_stop,
        worker,
        state,
        unbounded,
    };
    (
        Box::new(tokio_util::io::StreamReader::new(Box::pin(stream))),
        insights,
        handle,
    )
}

#[cfg(test)]
mod tests {
    use super::super::install_file::{
        ipc_install_file, InstallFileArgs, InstallFileMode, InstallFileSource, InstallResult,
    };
    use super::*;
    use crate::utils::error::TAResult;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    type Requests = Arc<Mutex<HashMap<u64, usize>>>;

    /// Serves `data` by range on 127.0.0.1 and counts the requests per range
    /// start. `last(start, end, nth)` is the last byte sent for the `nth`
    /// request (from 1) of a range; the headers always announce the whole range.
    async fn range_server(
        data: Arc<Vec<u8>>,
        last: impl Fn(usize, usize, usize) -> usize + Send + Sync + 'static,
    ) -> (String, Requests, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/package", listener.local_addr().unwrap());
        let requests = Requests::default();
        let (counts, last) = (requests.clone(), Arc::new(last));
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (data, counts, last) = (data.clone(), counts.clone(), last.clone());
                tokio::spawn(async move {
                    let mut header = Vec::new();
                    while !header.ends_with(b"\r\n\r\n") {
                        header.push(socket.read_u8().await.unwrap());
                    }
                    let header = String::from_utf8(header).unwrap().to_lowercase();
                    let range = header
                        .lines()
                        .find_map(|l| l.strip_prefix("range: bytes="))
                        .unwrap();
                    let (start, end) = range.split_once('-').unwrap();
                    let start: usize = start.parse().unwrap();
                    let end: usize = end.parse().unwrap();
                    let nth = {
                        let mut counts = counts.lock().unwrap();
                        let count = counts.entry(start as u64).or_default();
                        *count += 1;
                        *count
                    };
                    let header = format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", data.len(), end - start + 1);
                    // the client hangs up early once a download failed
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&data[start..=last(start, end, nth)]).await;
                });
            }
        });
        (url, requests, server)
    }

    fn sliced_args(parts: &[(u64, u64)], target: &std::path::Path, size: usize) -> InstallFileArgs {
        InstallFileArgs {
            mode: InstallFileMode::Direct(InstallFileSource::Sliced {
                parts: parts.to_vec(),
                skip_decompress: false,
            }),
            target: target.to_string_lossy().into_owned(),
            output_size: size as u64,
            old: None,
            md5: None,
            xxh: None,
            clear_installer_index_mark: None,
            initial_used: 0,
        }
    }

    struct JobRun {
        result: TAResult<InstallResult>,
        stats: super::super::network::Stats,
        /// Every request the job made.
        insights: Vec<crate::dfs::InsightItem>,
    }

    /// Runs `args` as the only job of a fresh download session whose URLs all
    /// resolve to `url`.
    async fn in_job(url: String, dir: &std::path::Path, args: InstallFileArgs) -> JobRun {
        let id = uuid::Uuid::new_v4().to_string();
        begin(Config {
            id: id.clone(),
            concurrency: 16,
            dl_dir: dir.to_string_lossy().into_owned(),
            prefetch_bytes: 256 * 1024 * 1024,
            slow_speed_bytes: crate::session::download_plan::DEFAULT_SLOW_SPEED_BYTES,
            max_retries: crate::session::download_plan::DEFAULT_MAX_RETRIES,
            total_parts: match &args.mode {
                InstallFileMode::Direct(InstallFileSource::Sliced { parts, .. }) => parts.len(),
                _ => 1,
            },
        });
        let ctx = context(
            &Job {
                session: id.clone(),
                large: true,
                part_delta: 0,
            },
            true,
        )
        .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel::<(Resolve, bool)>();
        let resolver = tokio::spawn(async move {
            while let Some((query, _)) = rx.recv().await {
                reply(Reply {
                    id: query.id,
                    url: Ok(url.clone()),
                });
            }
        });
        let run = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            RESOLVER.scope(
                tx,
                CURRENT.scope(
                    ctx.clone(),
                    super::super::network::measure(super::super::progress_noop(), |notify| {
                        ipc_install_file(args, notify)
                    }),
                ),
            ),
        )
        .await;
        finish(&ctx);
        end(&id);
        resolver.abort();
        let (result, stats) = run.expect("job timed out");
        let insights = ctx
            .insights
            .lock()
            .unwrap()
            .iter()
            .map(|i| i.lock().unwrap().clone())
            .collect();
        JobRun {
            result,
            stats,
            insights,
        }
    }

    // 合成不可压缩数据使分片跨越 Zstd 帧内部；中间片断流一次，覆盖落盘重试。
    #[tokio::test]
    async fn sliced_zstd_retries_range_and_cleans_prefetch() {
        let mut seed = 13u64;
        let data: Vec<u8> = (0..300_000)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect();
        let packed = Arc::new(zstd::encode_all(data.as_slice(), 1).unwrap());
        let len = packed.len() as u64;
        let parts = crate::session::download_plan::Policy {
            upper: len / 4,
            maximum: len / 3,
            ..Default::default()
        }
        .split(crate::session::download_plan::Range { start: 0, len });
        let retry_offset = parts[1].start as usize;
        let parts: Vec<_> = parts.iter().map(|p| (p.start, p.len)).collect();
        let (url, requests, server) = range_server(packed, move |start, end, nth| {
            if start == retry_offset && nth == 1 {
                start + 31
            } else {
                end
            }
        })
        .await;
        let dir = std::env::temp_dir().join(format!("kachina-slices-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let target = dir.join("output");
        let run = in_job(url, &dir, sliced_args(&parts, &target, data.len())).await;
        server.abort();

        run.result.unwrap();
        assert_eq!(tokio::fs::read(&target).await.unwrap(), data);
        assert_eq!(
            requests.lock().unwrap().get(&(retry_offset as u64)),
            Some(&2)
        );
        assert_eq!(run.stats.network.bytes, len + 32);
        assert_eq!(run.stats.network.active, 0);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        tokio::fs::remove_file(target).await.unwrap();
        tokio::fs::remove_dir(dir).await.unwrap();
    }

    /// Offsets of the block headers in a zstd frame without a dictionary.
    fn block_headers(frame: &[u8]) -> Vec<usize> {
        let descriptor = frame[4];
        let single_segment = descriptor & 0x20 != 0;
        let content_size = match descriptor >> 6 {
            0 => usize::from(single_segment),
            1 => 2,
            2 => 4,
            _ => 8,
        };
        let mut at = 5 + usize::from(!single_segment) + content_size;
        let mut headers = Vec::new();
        loop {
            let header = u32::from_le_bytes([frame[at], frame[at + 1], frame[at + 2], 0]);
            headers.push(at);
            let rle = (header >> 1) & 3 == 1;
            at += 3 + if rle { 1 } else { (header >> 3) as usize };
            if header & 1 == 1 {
                return headers;
            }
        }
    }

    /// Data the decoder rejects is recorded on the part that delivered it; a
    /// hash that does not match, on every part.
    #[tokio::test]
    async fn bad_sliced_data_is_recorded_on_the_part_that_sent_it() {
        use crate::utils::code::{extract, Extracted, HASH_MISMATCH};
        let mut seed = 29u64;
        let data: Vec<u8> = (0..6 << 20)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed & 15) as u8
            })
            .collect();
        let packed = zstd::encode_all(data.as_slice(), 1).unwrap();
        let len = packed.len() as u64;
        let third = len / 3;
        let parts = [(0, third), (third, third), (2 * third, len - third * 2)];
        let reach = super::super::install_file::UNDECODABLE_REACH;
        // a block header in the middle part, far enough from both of its ends
        let header = block_headers(&packed)
            .into_iter()
            .find(|&at| at as u64 > third + reach && (at as u64) < 2 * third - reach)
            .unwrap();
        let mut broken = packed.clone();
        broken[header] |= 0b110; // reserved block type
        let dir = std::env::temp_dir().join(format!("kachina-blame-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let target = dir.join("output");
        let errors = |run: &JobRun| -> Vec<Option<String>> {
            parts
                .iter()
                .map(|&(start, _)| {
                    run.insights
                        .iter()
                        .find(|i| i.range.first().is_some_and(|r| u64::from(r.0) == start))
                        .and_then(|i| i.error.clone())
                })
                .collect()
        };
        let hash_mismatch = |run: &JobRun| {
            matches!(
                extract(&run.result.as_ref().unwrap_err().error),
                Extracted::Coded(c) if c.code == HASH_MISMATCH
            )
        };

        let (url, _, server) = range_server(Arc::new(broken), |_, end, _| end).await;
        let run = in_job(url, &dir, sliced_args(&parts, &target, data.len())).await;
        server.abort();
        assert!(hash_mismatch(&run));
        let blamed = errors(&run);
        assert_eq!(blamed[0], None);
        assert_eq!(blamed[1].as_deref(), Some(HASH_MISMATCH));
        assert_ne!(blamed[2].as_deref(), Some(HASH_MISMATCH));

        let (url, _, server) = range_server(Arc::new(packed), |_, end, _| end).await;
        let args = InstallFileArgs {
            xxh: Some("0".into()),
            ..sliced_args(&parts, &target, data.len())
        };
        let run = in_job(url, &dir, args).await;
        server.abort();
        assert!(hash_mismatch(&run));
        assert!(errors(&run)
            .iter()
            .all(|e| e.as_deref() == Some(HASH_MISMATCH)));
        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    /// A `#range=` fragment in the URL the session resolves pins the physical
    /// window: the node is asked for it, not for the part's logical offset.
    #[tokio::test]
    async fn url_fragment_range_overrides_the_part_window() {
        let data: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let (url, requests, server) = range_server(Arc::new(data.clone()), |_, end, _| end).await;
        let url = format!("{url}#range=100-199&cert=00ff");
        let dir = std::env::temp_dir().join(format!("kachina-frag-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let target = dir.join("output");
        let args = InstallFileArgs {
            mode: InstallFileMode::Direct(InstallFileSource::Sliced {
                parts: vec![(0, 16)],
                skip_decompress: true,
            }),
            target: target.to_string_lossy().into_owned(),
            output_size: 100,
            old: None,
            md5: None,
            xxh: None,
            clear_installer_index_mark: None,
            initial_used: 0,
        };
        let run = in_job(url, &dir, args).await;
        server.abort();

        run.result.unwrap();
        assert_eq!(tokio::fs::read(&target).await.unwrap(), &data[100..=199]);
        assert_eq!(requests.lock().unwrap().get(&100), Some(&1));
        assert!(requests.lock().unwrap().get(&0).is_none());
        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[tokio::test]
    async fn cancel_while_waiting_for_slot_requests_no_url() {
        let id = uuid::Uuid::new_v4().to_string();
        begin(Config {
            id: id.clone(),
            concurrency: 1,
            dl_dir: String::new(),
            prefetch_bytes: 0,
            slow_speed_bytes: crate::session::download_plan::DEFAULT_SLOW_SPEED_BYTES,
            max_retries: crate::session::download_plan::DEFAULT_MAX_RETRIES,
            total_parts: 1,
        });
        let ctx = context(
            &Job {
                session: id.clone(),
                large: true,
                part_delta: 0,
            },
            true,
        )
        .unwrap();
        let held = ctx.session.large.clone().acquire_owned().await.unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel::<(Resolve, bool)>();
        let open = tokio::spawn(RESOLVER.scope(
            tx,
            CURRENT.scope(ctx.clone(), async {
                crate::fs::create_resolved_stream(0, 16, None, true)
                    .await
                    .map(|_| ())
                    .map_err(|err| err.error)
            }),
        ));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        cancel(&id);
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), open)
            .await
            .unwrap()
            .unwrap();
        drop(held);
        end(&id);
        assert!(result
            .unwrap_err()
            .downcast_ref::<crate::utils::code::Cancelled>()
            .is_some());
        assert!(rx.try_recv().is_err());
    }

    /// Runs `args` with customizable `Config` options and captures `Progress::File` snapshots.
    async fn in_job_with_config(
        url: String,
        config: Config,
        args: InstallFileArgs,
    ) -> (JobRun, Vec<super::super::file_progress::Snapshot>) {
        let id = config.id.clone();
        begin(config);
        let ctx = context(
            &Job {
                session: id.clone(),
                large: true,
                part_delta: 0,
            },
            true,
        )
        .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel::<(Resolve, bool)>();
        let resolver = tokio::spawn(async move {
            while let Some((query, _)) = rx.recv().await {
                reply(Reply {
                    id: query.id,
                    url: Ok(url.clone()),
                });
            }
        });
        let file_snaps = Arc::new(Mutex::new(Vec::new()));
        let snaps_cb = file_snaps.clone();
        let notify = super::super::progress_notify(move |p| {
            if let super::super::Progress::File(f) = p {
                snaps_cb.lock().unwrap().push(f);
            }
        });
        let run = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            RESOLVER.scope(
                tx,
                CURRENT.scope(
                    ctx.clone(),
                    super::super::network::measure(notify, |notify| ipc_install_file(args, notify)),
                ),
            ),
        )
        .await;
        finish(&ctx);
        end(&id);
        resolver.abort();
        let (result, stats) = run.expect("job timed out");
        let insights = ctx
            .insights
            .lock()
            .unwrap()
            .iter()
            .map(|i| i.lock().unwrap().clone())
            .collect();
        let snaps = file_snaps.lock().unwrap().clone();
        (
            JobRun {
                result,
                stats,
                insights,
            },
            snaps,
        )
    }

    /// Flexible range server whose handler produces the exact bytes to send for
    /// `(start, end, nth)` while still announcing `Content-Length = end - start + 1`.
    async fn custom_range_server(
        total_len: usize,
        body_for: impl Fn(usize, usize, usize) -> Vec<u8> + Send + Sync + 'static,
    ) -> (String, Requests, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/package", listener.local_addr().unwrap());
        let requests = Requests::default();
        let (counts, body_for) = (requests.clone(), Arc::new(body_for));
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (counts, body_for) = (counts.clone(), body_for.clone());
                tokio::spawn(async move {
                    let mut header = Vec::new();
                    while !header.ends_with(b"\r\n\r\n") {
                        if let Ok(b) = socket.read_u8().await {
                            header.push(b);
                        } else {
                            return;
                        }
                    }
                    let header = String::from_utf8(header).unwrap().to_lowercase();
                    let range = header
                        .lines()
                        .find_map(|l| l.strip_prefix("range: bytes="))
                        .unwrap();
                    let (start, end) = range.split_once('-').unwrap();
                    let start: usize = start.parse().unwrap();
                    let end: usize = end.parse().unwrap();
                    let nth = {
                        let mut counts = counts.lock().unwrap();
                        let count = counts.entry(start as u64).or_default();
                        *count += 1;
                        *count
                    };
                    let body = body_for(start, end, nth);
                    let resp = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total_len}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        end - start + 1
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });
        (url, requests, server)
    }

    #[test]
    fn session_reference_speed_uses_max_of_active_fair_share_and_completed_median() {
        let id = uuid::Uuid::new_v4().to_string();
        begin(Config {
            id: id.clone(),
            concurrency: 4,
            dl_dir: String::new(),
            prefetch_bytes: 0,
            slow_speed_bytes: 30 * 1024,
            max_retries: 2,
            total_parts: 4,
        });
        let ctx = context(
            &Job {
                session: id.clone(),
                large: true,
                part_delta: 0,
            },
            false,
        )
        .unwrap();
        let s = &ctx.session;

        // Active body-phase fair share: two streams (2 MiB/s and 200 KiB/s -> mean 1.1 MiB/s)
        let g1 = s.register_active_stream();
        let g2 = s.register_active_stream();
        g1.stats().update(2 * 1024 * 1024, Duration::from_secs(1));
        g2.stats().update(200 * 1024, Duration::from_secs(1));
        let expected_fair = (2 * 1024 * 1024 + 200 * 1024) as f64 / 2.0;
        assert!((s.reference_speed() - expected_fair).abs() < 1.0);

        // Tiny fast part (< 1 MiB and < 2s) must NOT enter completed median
        s.record_completed_part(
            100 * 1024,
            Duration::from_millis(500),
            Duration::from_millis(500),
        );
        assert!((s.reference_speed() - expected_fair).abs() < 1.0);

        // Qualified completed parts: 2 MiB in 1s (2 MiB/s) and 4 MiB in 1s (4 MiB/s) -> median 3 MiB/s
        s.record_completed_part(
            2 * 1024 * 1024,
            Duration::from_secs(1),
            Duration::from_secs(1),
        );
        s.record_completed_part(
            4 * 1024 * 1024,
            Duration::from_secs(1),
            Duration::from_secs(1),
        );
        // Even after fast active stream finishes leaving only the slow 200 KiB/s stream,
        // completed median (3 MiB/s) keeps `ref` from collapsing.
        drop(g1);
        let expected_median = 3.0 * 1024.0 * 1024.0;
        assert!((s.reference_speed() - expected_median).abs() < 1.0);
        drop(g2);
        end(&id);
    }

    #[tokio::test]
    async fn consuming_part_resume_skips_delivered_bytes_without_double_progress() {
        let mut seed = 41u64;
        let data: Vec<u8> = (0..512 * 1024)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect();
        let packed = Arc::new(zstd::encode_all(data.as_slice(), 1).unwrap());
        let len = packed.len() as u64;
        let parts = [(0u64, len)];
        // First request hands out half the compressed bytes then drops; second sends full part
        let cut = packed.len() / 2;
        let (url, requests, server) =
            range_server(
                packed,
                move |start, end, nth| {
                    if nth == 1 {
                        start + cut - 1
                    } else {
                        end
                    }
                },
            )
            .await;
        let dir = std::env::temp_dir().join(format!("kachina-resume-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let target = dir.join("output");
        let id = uuid::Uuid::new_v4().to_string();
        let (run, snaps) = in_job_with_config(
            url,
            Config {
                id,
                concurrency: 4,
                dl_dir: dir.to_string_lossy().into_owned(),
                prefetch_bytes: 0,
                slow_speed_bytes: 30 * 1024,
                max_retries: 2,
                total_parts: 1,
            },
            sliced_args(&parts, &target, data.len()),
        )
        .await;
        server.abort();

        run.result.unwrap();
        assert_eq!(tokio::fs::read(&target).await.unwrap(), data);
        assert_eq!(requests.lock().unwrap().get(&0), Some(&2));
        // File progress must advance monotonically and never double-count the skipped bytes.
        let last = snaps.last().expect("progress snapshots emitted");
        assert!(last.finished);
        assert_eq!(last.completed, data.len() as u64);
        assert_eq!(last.processed, data.len() as u64);
        for w in snaps.windows(2) {
            assert!(w[1].completed >= w[0].completed, "progress regressed");
        }
        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[tokio::test]
    async fn decode_side_retry_deducts_only_requested_parts_and_respects_budget() {
        let mut seed = 73u64;
        let data: Vec<u8> = (0..6 << 20)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed & 15) as u8
            })
            .collect();
        let packed = Arc::new(zstd::encode_all(data.as_slice(), 1).unwrap());
        let len = packed.len() as u64;
        let third = len / 3;
        let parts = [(0, third), (third, third), (2 * third, len - 2 * third)];
        let reach = super::super::install_file::UNDECODABLE_REACH;
        let header = block_headers(&packed)
            .into_iter()
            .find(|&at| at as u64 > third + reach && (at as u64) < 2 * third - reach)
            .unwrap();
        let packed_srv = packed.clone();
        let (url, requests, server) = custom_range_server(packed.len(), move |start, end, nth| {
            let mut slice = packed_srv[start..=end].to_vec();
            // Attempt 1 of part 1 returns corrupt zstd block header (decode-side error before part 2 is requested).
            if start as u64 == third && nth == 1 {
                slice[header - start] |= 0b110;
            }
            // Attempt 1 of part 2 truncates (download-side error): succeeds ONLY if part 2 was NOT deducted on decode error!
            if start as u64 == 2 * third && nth == 1 {
                slice.truncate(16);
            }
            slice
        })
        .await;
        let dir =
            std::env::temp_dir().join(format!("kachina-decode-retry-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let target = dir.join("output");
        let (run, _) = in_job_with_config(
            url,
            Config {
                id: uuid::Uuid::new_v4().to_string(),
                concurrency: 4,
                dl_dir: dir.to_string_lossy().into_owned(),
                prefetch_bytes: 0, // disable prefetch so part 2 is unrequested during attempt 1
                slow_speed_bytes: 30 * 1024,
                max_retries: 1, // N = 1 -> each part allowed at most 2 requests
                total_parts: 3,
            },
            sliced_args(&parts, &target, data.len()),
        )
        .await;
        server.abort();

        run.result.unwrap();
        assert_eq!(tokio::fs::read(&target).await.unwrap(), data);
        {
            let counts = requests.lock().unwrap();
            assert_eq!(counts.get(&0), Some(&2));
            assert_eq!(counts.get(&third), Some(&2));
            assert_eq!(counts.get(&(2 * third)), Some(&2));
        }
        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[tokio::test]
    async fn part_insights_records_and_blames_per_request_after_mid_part_resume() {
        use crate::utils::code::HASH_MISMATCH;
        let mut seed = 97u64;
        let data: Vec<u8> = (0..4 << 20)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed & 15) as u8
            })
            .collect();
        let packed = Arc::new(zstd::encode_all(data.as_slice(), 1).unwrap());
        let len = packed.len();
        let reach = super::super::install_file::UNDECODABLE_REACH as usize;
        let mid = len / 2;
        let bad_header = block_headers(&packed)
            .into_iter()
            .find(|&at| at > mid + reach && at + 16 < len)
            .unwrap();
        let packed_srv = packed.clone();
        let (url, _, server) = custom_range_server(len, move |start, end, nth| {
            let mut slice = packed_srv[start..=end].to_vec();
            if nth == 1 {
                // First request delivers clean first half then cuts off (download-side)
                slice.truncate(mid);
            } else {
                // Resumed request delivers corrupt block header in the second half (decode-side)
                slice[bad_header - start] |= 0b110;
            }
            slice
        })
        .await;
        let dir =
            std::env::temp_dir().join(format!("kachina-blame-resume-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let target = dir.join("output");
        let (run, _) = in_job_with_config(
            url,
            Config {
                id: uuid::Uuid::new_v4().to_string(),
                concurrency: 4,
                dl_dir: dir.to_string_lossy().into_owned(),
                prefetch_bytes: 0,
                slow_speed_bytes: 30 * 1024,
                max_retries: 1,
                total_parts: 1,
            },
            sliced_args(&[(0, len as u64)], &target, data.len()),
        )
        .await;
        server.abort();
        assert!(run.result.is_err());
        assert_eq!(
            run.insights.len(),
            2,
            "both requests must be recorded: {:?}",
            run.insights
        );
        // Request 1 failed on download-side (truncated), Request 2 delivered bad data and gets HASH_MISMATCH
        assert_ne!(run.insights[0].error.as_deref(), Some(HASH_MISMATCH));
        assert!(run.insights[0].error.is_some());
        assert_eq!(run.insights[1].error.as_deref(), Some(HASH_MISMATCH));
        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[tokio::test]
    async fn budget_exhausted_fails_on_hard_error_and_respects_max_retries() {
        let data = Arc::new(vec![0x5Au8; 64 * 1024]);
        for max_retries in [0u8, 2u8] {
            let (url, requests, server) =
                range_server(data.clone(), |start, _, _| start + 15).await;
            let dir = std::env::temp_dir().join(format!("kachina-budget-{}", uuid::Uuid::new_v4()));
            tokio::fs::create_dir_all(&dir).await.unwrap();
            let target = dir.join("output");
            let args = InstallFileArgs {
                mode: InstallFileMode::Direct(InstallFileSource::Sliced {
                    parts: vec![(0, data.len() as u64)],
                    skip_decompress: true,
                }),
                target: target.to_string_lossy().into_owned(),
                output_size: data.len() as u64,
                old: None,
                md5: None,
                xxh: None,
                clear_installer_index_mark: None,
                initial_used: 0,
            };
            let (run, _) = in_job_with_config(
                url,
                Config {
                    id: uuid::Uuid::new_v4().to_string(),
                    concurrency: 4,
                    dl_dir: dir.to_string_lossy().into_owned(),
                    prefetch_bytes: 0,
                    slow_speed_bytes: 30 * 1024,
                    max_retries,
                    total_parts: 1,
                },
                args,
            )
            .await;
            server.abort();
            assert!(run.result.is_err());
            assert_eq!(
                requests.lock().unwrap().get(&0).copied(),
                Some(usize::from(max_retries) + 1)
            );
            let _ = tokio::fs::remove_dir_all(dir).await;
        }
    }

    #[tokio::test]
    async fn prefetch_cancelled_while_waiting_for_slot_keeps_requested_false() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/package", listener.local_addr().unwrap());
        let (hold_tx, mut hold_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut header = Vec::new();
            while !header.ends_with(b"\r\n\r\n") {
                header.push(socket.read_u8().await.unwrap());
            }
            let resp = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-1023/2048\r\nContent-Length: 1024\r\nConnection: close\r\n\r\n";
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.write_all(&[0xABu8; 64]).await;
            let _ = (&mut hold_rx).await;
        });

        let dir = std::env::temp_dir().join(format!("kachina-q102-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        begin(Config {
            id: id.clone(),
            concurrency: 1,
            dl_dir: dir.to_string_lossy().into_owned(),
            prefetch_bytes: 1024 * 1024,
            slow_speed_bytes: crate::session::download_plan::DEFAULT_SLOW_SPEED_BYTES,
            max_retries: 1,
            total_parts: 2,
        });
        let ctx = context(
            &Job {
                session: id.clone(),
                large: true,
                part_delta: 0,
            },
            true,
        )
        .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel::<(Resolve, bool)>();
        let resolved = Arc::new(Mutex::new(Vec::<u64>::new()));
        let resolved_cb = resolved.clone();
        let resolver = tokio::spawn(async move {
            while let Some((query, _)) = rx.recv().await {
                resolved_cb.lock().unwrap().push(query.offset);
                reply(Reply {
                    id: query.id,
                    url: Ok(url.clone()),
                });
            }
        });

        let outcome = RESOLVER
            .scope(
                tx,
                CURRENT.scope(ctx.clone(), async {
                    let (mut reader, _insights, handle) = stream_parts(
                        StreamSpec::Sliced(vec![(0, 1024), (1024, 1024)]),
                        vec![0, 0],
                    );
                    let mut buf = [0u8; 64];
                    reader.read_exact(&mut buf).await.unwrap();
                    // Wait until prefetch has acquired its disk permit and created its .part file before open_part_spec.
                    let has_part_file = || {
                        std::fs::read_dir(&dir)
                            .ok()
                            .into_iter()
                            .flatten()
                            .flatten()
                            .any(|entry| {
                                entry.path().extension().and_then(|s| s.to_str()) == Some("part")
                            })
                    };
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                    while ctx.session.disk.available_permits() == 1024 * 1024 || !has_part_file() {
                        assert!(
                            tokio::time::Instant::now() < deadline,
                            "prefetch task never reached .part creation while waiting for slot"
                        );
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                    assert_eq!(ctx.session.disk.available_permits(), 1024 * 1024 - 1024);
                    for _ in 0..4 {
                        tokio::task::yield_now().await;
                    }
                    drop(reader);
                    handle.finish(false).await.unwrap()
                }),
            )
            .await;

        let _ = hold_tx.send(());
        finish(&ctx);
        end(&id);
        resolver.abort();
        server.abort();
        let _ = tokio::fs::remove_dir_all(dir).await;

        assert_eq!(outcome.requested, vec![true, false]);
        assert_eq!(outcome.used, vec![0, 0]);
        assert_eq!(*resolved.lock().unwrap(), vec![0]);
    }
}
