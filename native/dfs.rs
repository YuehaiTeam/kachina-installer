use anyhow::{anyhow, Context};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;

use crate::{
    utils::{error::TAResult, url::HttpContextExt},
    API_CLIENT,
};

#[derive(Serialize, Debug)]
pub struct HttpGetResponse {
    pub status_code: u16,
    pub headers: HashMap<String, String>,
    pub body: String,
    pub final_url: String,
}

// DFS2 data structures
#[derive(Deserialize, Serialize, Debug)]
pub struct Dfs2Metadata {
    pub resource_version: String,
    pub name: String,
    pub data: Option<Dfs2Data>,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct Dfs2Data {
    pub index: std::collections::HashMap<String, Dfs2FileInfo>,
    pub metadata: crate::utils::metadata::RepoMetadata,
    pub installer_end: u32,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct Dfs2FileInfo {
    pub name: String,
    pub offset: u32,
    pub raw_offset: u32,
    pub size: u32,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct Dfs2SessionRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunks: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub challenge: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extras: Option<serde_json::Value>,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct Dfs2SessionResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tries: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub challenge: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct Dfs2BatchChunkRequest {
    pub chunks: Vec<String>,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct Dfs2ChunkUrlResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct Dfs2BatchChunkResponse {
    pub urls: HashMap<String, Dfs2ChunkUrlResult>,
}

#[derive(Clone, Deserialize, Serialize, Debug, PartialEq, Eq)]
pub struct InsightItem {
    pub url: String,
    pub ttfb: u32, // 首字节时间(ms)
    pub time: u32, // 纯下载时间(ms) = 总时间 - TTFB
    pub size: u32, // 实际下载字节数
    pub error: Option<String>,
    #[serde(default)]
    pub range: Vec<(u32, u32)>, // HTTP Range请求范围
    #[serde(default)]
    pub mode: Option<String>, // 安装模式
}

/// Non-2xx answer from a DFS / metadata endpoint. Typed so classifiers can tell
/// "the server answered with an error" from "the server was unreachable"
/// without parsing text; `body` is capped so it can travel as `Coded.detail`.
#[derive(Debug)]
pub struct HttpStatus {
    pub status: u16,
    pub body: String,
}

impl HttpStatus {
    pub fn new(status: u16, body: impl Into<String>) -> Self {
        let mut body: String = body.into();
        if body.len() > 512 {
            let mut cut = 512;
            while !body.is_char_boundary(cut) {
                cut -= 1;
            }
            body.truncate(cut);
        }
        Self { status, body }
    }
}

impl std::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.body.is_empty() {
            write!(f, "{}", self.status)
        } else {
            write!(f, "{}: {}", self.status, self.body)
        }
    }
}

impl std::error::Error for HttpStatus {}

/// The dfs2 server's refusal for a range it cannot sign into one URL: under
/// dynamic slicing a merged window may span shards no single node serves.
/// Seeing it means the merged request is unsatisfiable — the answer does
/// not change on retry, so the caller should fall back to whole files.
pub const RANGE_NOT_SATISFIABLE: &str = "ERR_RANGE_NOT_SATISFIABLE";

/// Whether the error chain carries the dfs2 refusal for an unsatisfiable
/// range. The code reaches callers as text (a `Reply.url` error string, or
/// the `{:#}` chain an `IpcError` carries across the pipe), so matching is
/// by content, not by type.
pub fn is_range_not_satisfiable(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.to_string().contains(RANGE_NOT_SATISFIABLE))
}

async fn status_error(res: reqwest::Response) -> anyhow::Error {
    let status = res.status().as_u16();
    let body = res.text().await.unwrap_or_default();
    anyhow::Error::new(HttpStatus::new(status, body))
}

fn parse_json<T: serde::de::DeserializeOwned>(body: &str) -> anyhow::Result<T> {
    serde_json::from_str(body).with_context(|| {
        let mut cut = body.len().min(512);
        while !body.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("parse JSON: {}", &body[..cut])
    })
}

/// Record the error class once: a code already present is not overwritten by
/// a later, less specific one.
pub fn apply_insight_error(insight: &mut InsightItem, err: &anyhow::Error) {
    if insight.error.is_some() {
        return;
    }
    insight.error = Some(crate::utils::code::insight_code(err));
}

pub fn is_remote_insight_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("http3://")
        || lower.starts_with("h3://")
        || lower.starts_with("h3wt://")
        || lower.starts_with("ssh+http://")
        || lower.starts_with("sftp://")
}

#[derive(Deserialize, Serialize, Debug)]
pub struct Dfs2SessionInsights {
    pub servers: Vec<InsightItem>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Dfs2SessionStatus {
    Completed,
    Failed,
    Cancelled,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct Dfs2DeleteRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub insights: Option<Dfs2SessionInsights>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<Dfs2SessionStatus>,
}

// DFS2 API commands
pub async fn get_dfs2_metadata(
    api_url: String,
) -> anyhow::Result<(Dfs2Metadata, crate::session::download_plan::Policy)> {
    let url_with_metadata = if api_url.contains('?') {
        format!("{}&with_metadata=1", api_url)
    } else {
        format!("{}?with_metadata=1", api_url)
    };

    let res = API_CLIENT
        .get(&url_with_metadata)
        .send()
        .await
        .with_http_context("get_dfs2_metadata", &url_with_metadata)?;

    if !res.status().is_success() {
        return Err(status_error(res).await);
    }

    let hints = res.headers();
    let number = |name| {
        hints
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
    };
    let policy = crate::session::download_plan::Policy::from_hints(
        number("dfs-max-part-bytes"),
        number("dfs-preferred-part-upper-bytes"),
        number("dfs-preferred-part-lower-bytes"),
        number("dfs-download-concurrency").and_then(|n| usize::try_from(n).ok()),
        number("dfs-slow-speed-bytes"),
        number("dfs-max-retries"),
    );
    let body_text = res
        .text()
        .await
        .with_http_context("get_dfs2_metadata", &url_with_metadata)
        .context("read response body")?;

    Ok((parse_json(&body_text)?, policy))
}

pub async fn create_dfs2_session(
    api_url: String,
    chunks: Option<Vec<String>>,
    version: Option<String>,
    challenge_response: Option<String>,
    session_id: Option<String>,
    extras: Option<serde_json::Value>,
) -> anyhow::Result<Dfs2SessionResponse> {
    let request_body = Dfs2SessionRequest {
        chunks,
        sid: session_id,
        challenge: challenge_response,
        version,
        extras,
    };

    let res = API_CLIENT
        .post(&api_url)
        .json(&request_body)
        .send()
        .await
        .with_http_context("create_dfs2_session", &api_url)?;

    let status = res.status();
    let body_text = res
        .text()
        .await
        .with_http_context("create_dfs2_session", &api_url)
        .context("read response body")?;

    tracing::info!("Response body: {}", body_text);

    // 402 carries the challenge in the body
    if !status.is_success() && status != reqwest::StatusCode::PAYMENT_REQUIRED {
        return Err(anyhow::Error::new(HttpStatus::new(
            status.as_u16(),
            body_text,
        )));
    }

    parse_json(&body_text)
}

pub async fn get_dfs2_batch_chunk_urls(
    session_api_url: String,
    chunks: Vec<String>,
) -> anyhow::Result<Dfs2BatchChunkResponse> {
    let request_body = Dfs2BatchChunkRequest { chunks };

    let res = API_CLIENT
        .post(&session_api_url)
        .json(&request_body)
        .send()
        .await
        .with_http_context("get_dfs2_batch_chunk_urls", &session_api_url)?;

    if !res.status().is_success() {
        return Err(status_error(res).await);
    }

    let body_text = res
        .text()
        .await
        .with_http_context("get_dfs2_batch_chunk_urls", &session_api_url)
        .context("read response body")?;

    parse_json(&body_text)
}

/// Ending the session is on the way to the commit, so the user waits for it.
pub const END_SESSION_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn end_dfs2_session(
    session_api_url: String,
    insights: Option<Dfs2SessionInsights>,
    status: Option<Dfs2SessionStatus>,
) -> anyhow::Result<()> {
    let request_body = Dfs2DeleteRequest { insights, status };

    let res = API_CLIENT
        .delete(&session_api_url)
        .json(&request_body)
        .timeout(END_SESSION_TIMEOUT)
        .send()
        .await
        .with_http_context("end_dfs2_session", &session_api_url)?;

    if !res.status().is_success() {
        return Err(status_error(res).await);
    }
    Ok(())
}

pub async fn solve_dfs2_challenge(challenge_type: String, data: String) -> Result<String, String> {
    match challenge_type.as_str() {
        "md5" => {
            // Split data into "hash/source"
            let parts: Vec<&str> = data.split('/').collect();
            if parts.len() != 2 {
                return Err("Invalid challenge data format".to_string());
            }

            let target_hash = parts[0];
            let source = parts[1];

            // Try to find the solution by appending hex values
            for i in 0..=255 {
                let candidate = format!("{}{:02x}", source, i);
                let hash = chksum_md5::hash(candidate.as_bytes()).to_hex_lowercase();
                if hash == target_hash {
                    return Ok(candidate);
                }
            }

            Err("Failed to solve MD5 challenge".to_string())
        }
        "sha256" => {
            // Split data into "hash/source"
            let parts: Vec<&str> = data.split('/').collect();
            if parts.len() != 2 {
                return Err("Invalid challenge data format".to_string());
            }

            let target_hash = parts[0].to_string();
            let source = parts[1].to_string();

            // Use spawn_blocking for CPU-intensive SHA256 computation
            let result = tokio::task::spawn_blocking(move || -> Result<String, String> {
                use sha2::{Digest, Sha256};

                // Try different suffix lengths - start with reasonable range
                for suffix_len in 1..=8u32 {
                    let max_val = 16_u64.pow(suffix_len);

                    for i in 0..max_val {
                        let suffix = format!("{:0width$x}", i, width = suffix_len as usize);
                        let candidate = format!("{}{}", source, suffix);

                        let mut hasher = Sha256::new();
                        hasher.update(candidate.as_bytes());
                        let hash = format!("{:x}", hasher.finalize());

                        if hash == target_hash {
                            return Ok(candidate);
                        }
                    }
                }

                Err("Failed to solve SHA256 challenge".to_string())
            })
            .await
            .map_err(|e| format!("SHA256 challenge task failed: {}", e))?;

            result
        }
        "web" => {
            // TODO: Web challenges need to be handled by the frontend
            // as they may require user interaction (captcha, browser popup, etc.)
            Err("Web challenges must be handled by the frontend".to_string())
        }
        _ => Err(format!("Unsupported challenge type: {}", challenge_type)),
    }
}

pub async fn get_http_with_range(url: String, offset: u64, size: u64) -> TAResult<(u16, Vec<u8>)> {
    // A `#range=` fragment in a server-issued URL pins the physical window;
    // `range=0-` signs the whole file, which is fetched without a Range header.
    let (offset, size) = match crate::utils::url::fragment_range(&url) {
        Some(crate::utils::url::PinnedRange::Window(start, len)) => (start, len),
        Some(crate::utils::url::PinnedRange::Whole) => (0, 0),
        None => (offset, size),
    };
    let mut res = API_CLIENT.get(&url);
    if offset != 0 || size != 0 {
        res = res.header("Range", format!("bytes={}-{}", offset, offset + size - 1));
    }
    let mut res = res
        .send()
        .await
        .with_http_context("get_http_with_range", &url)?;
    let status = res.status();
    if !status.is_success() {
        return Err(status_error(res).await.into());
    }
    if offset != 0 && status != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(anyhow!("server ignored the range {offset}+{size}: {status}").into());
    }
    // at most `size` bytes: a server that ignores the range sends the whole
    // package
    let limit = if size == 0 { u64::MAX } else { size };
    let mut bytes = Vec::new();
    while (bytes.len() as u64) < limit {
        let Some(chunk) = res
            .chunk()
            .await
            .with_http_context("get_http_with_range", &url)?
        else {
            break;
        };
        bytes.extend_from_slice(&chunk);
    }
    bytes.truncate(usize::try_from(limit).unwrap_or(usize::MAX));

    Ok((status.as_u16(), bytes))
}

pub async fn http_get_request(
    url: String,
    ignore_redirects: Option<bool>,
    headers: Option<HashMap<String, String>>,
    timeout_ms: Option<u64>,
) -> anyhow::Result<HttpGetResponse> {
    // Send request — use a one-off raw client when redirect policy differs
    let response = if ignore_redirects.unwrap_or(false) {
        let client = reqwest::ClientBuilder::new()
            .user_agent(crate::capabilities::ua_string())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("create HTTP client")?;

        let mut rb = client.get(&url);
        if let Some(timeout) = timeout_ms {
            rb = rb.timeout(Duration::from_millis(timeout));
        }
        if let Some(ref custom_headers) = headers {
            for (key, value) in custom_headers {
                rb = rb.header(key, value);
            }
        }
        rb.send()
            .await
            .with_http_context("http_get_request", &url)?
    } else {
        let mut rb = API_CLIENT.get(&url);
        if let Some(timeout) = timeout_ms {
            rb = rb.timeout(Duration::from_millis(timeout));
        }
        if let Some(ref custom_headers) = headers {
            for (key, value) in custom_headers {
                rb = rb.header(key, value);
            }
        }
        rb.send()
            .await
            .with_http_context("http_get_request", &url)?
    };

    // Get final URL (after redirects)
    let final_url = if let Some(redirected_url) = response.headers().get("Location") {
        redirected_url.to_str().unwrap_or("").to_string()
    } else {
        response.url().to_string()
    };

    // Get status code
    let status_code = response.status().as_u16();

    // Extract headers
    let mut response_headers = HashMap::new();
    for (name, value) in response.headers() {
        if let Ok(value_str) = value.to_str() {
            response_headers.insert(name.to_string(), value_str.to_string());
        }
    }

    // Get response body
    let body = response
        .text()
        .await
        .with_http_context("http_get_request", &url)
        .context("read response body")?;

    Ok(HttpGetResponse {
        status_code,
        headers: response_headers,
        body,
        final_url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_url_gate_rejects_local_paths() {
        assert!(is_remote_insight_url("https://cdn.example.com/file"));
        assert!(is_remote_insight_url("http://127.0.0.1/a"));
        assert!(is_remote_insight_url("h3wt://node.example/path"));
        assert!(is_remote_insight_url("ssh+http://node.example/path"));
        assert!(!is_remote_insight_url(""));
        assert!(!is_remote_insight_url("unknown"));
        assert!(!is_remote_insight_url("file:///C:/pack.bin"));
        assert!(!is_remote_insight_url("C:\\pack.bin"));
    }

    #[test]
    fn range_not_satisfiable_is_recognized_in_the_chain() {
        let err = anyhow::anyhow!("resolve failed")
            .context(format!("http status: {RANGE_NOT_SATISFIABLE}"));
        assert!(is_range_not_satisfiable(&err));
        assert!(is_range_not_satisfiable(&anyhow::Error::msg(
            RANGE_NOT_SATISFIABLE.to_string()
        )));
        assert!(!is_range_not_satisfiable(&anyhow::anyhow!(
            "ERR_RANGE_INVALID"
        )));
    }

    #[test]
    fn insight_error_is_the_code_and_first_wins() {
        use crate::utils::code::{Attach, DOWNLOAD_STALLED, HASH_MISMATCH, INTERNAL_ERROR};
        let mut item = InsightItem {
            url: "https://x".to_string(),
            ttfb: 1,
            time: 1,
            size: 1,
            error: None,
            range: vec![],
            mode: None,
        };
        apply_insight_error(
            &mut item,
            &anyhow::anyhow!("mismatch").attach(HASH_MISMATCH),
        );
        assert_eq!(item.error.as_deref(), Some(HASH_MISMATCH));
        apply_insight_error(&mut item, &anyhow::anyhow!("x").attach(DOWNLOAD_STALLED));
        assert_eq!(item.error.as_deref(), Some(HASH_MISMATCH));

        item.error = None;
        apply_insight_error(&mut item, &anyhow::anyhow!("Failed to skip bytes"));
        assert_eq!(item.error.as_deref(), Some(INTERNAL_ERROR));

        let status = HttpStatus::new(503, "a".repeat(1000));
        assert_eq!(status.body.len(), 512);
        assert!(status.to_string().starts_with("503: "));
    }

    /// Serves each connection one fixed response.
    async fn answer_with(response: Vec<u8>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let response = response.clone();
                tokio::spawn(async move {
                    let mut request = [0u8; 4096];
                    let _ = sock.read(&mut request).await;
                    let _ = sock.write_all(&response).await;
                });
            }
        });
        format!("http://{addr}/pkg.exe")
    }

    /// The header read of a packed source takes at most what it asked for,
    /// refuses a range the server ignored, and fails on an error status.
    #[tokio::test]
    async fn ranged_read_checks_status_and_length() {
        let mut whole = b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n".to_vec();
        whole.extend(std::iter::repeat_n(7u8, 1_000_000));
        let url = answer_with(whole).await;
        let (status, head) = get_http_with_range(url.clone(), 0, 256).await.unwrap();
        assert_eq!((status, head.len()), (200, 256));
        assert!(get_http_with_range(url, 4096, 256).await.is_err());

        let url =
            answer_with(b"HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\n\r\nno".to_vec()).await;
        let err = get_http_with_range(url, 0, 256).await.unwrap_err();
        assert!(
            err.error.chain().any(|c| c.is::<HttpStatus>()),
            "{:#}",
            err.error
        );
    }

    #[test]
    fn delete_request_serializes_three_state_status_and_omits_none() {
        let none = serde_json::to_value(Dfs2DeleteRequest {
            insights: None,
            status: None,
        })
        .unwrap();
        assert_eq!(none, serde_json::json!({}));

        for (status, expected) in [
            (Dfs2SessionStatus::Completed, "completed"),
            (Dfs2SessionStatus::Failed, "failed"),
            (Dfs2SessionStatus::Cancelled, "cancelled"),
        ] {
            let v = serde_json::to_value(Dfs2DeleteRequest {
                insights: None,
                status: Some(status),
            })
            .unwrap();
            assert_eq!(v, serde_json::json!({ "status": expected }));
        }
    }

    #[tokio::test]
    async fn dfs2_metadata_parses_slow_speed_and_max_retries_headers() {
        let body = r#"{"resource_version":"1","name":"app","data":null}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\ndfs-slow-speed-bytes: 0\r\ndfs-max-retries: 9\r\n\r\n{}",
            body.len(),
            body
        );
        let url = answer_with(resp.into_bytes()).await;
        let (_, policy) = get_dfs2_metadata(url).await.unwrap();
        assert_eq!(policy.slow_speed_bytes, 0);
        assert_eq!(policy.max_retries, 4);

        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\ndfs-slow-speed-bytes: 5000\r\ndfs-max-retries: 0\r\n\r\n{}",
            body.len(),
            body
        );
        let url = answer_with(resp.into_bytes()).await;
        let (_, policy) = get_dfs2_metadata(url).await.unwrap();
        assert_eq!(
            policy.slow_speed_bytes,
            crate::session::download_plan::MIN_SLOW_SPEED_BYTES
        );
        assert_eq!(policy.max_retries, 0);
    }
}
