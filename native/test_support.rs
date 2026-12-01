use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(crate) type RangeRequests = Arc<Mutex<HashMap<u64, usize>>>;

/// Flexible HTTP Range server whose handler produces the exact bytes to send
/// for `(start, end, nth)` while still announcing `Content-Length = end - start + 1`.
pub(crate) async fn custom_range_server(
    total_len: usize,
    body_for: impl Fn(usize, usize, usize) -> Vec<u8> + Send + Sync + 'static,
) -> (String, RangeRequests, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/package", listener.local_addr().unwrap());
    let requests = RangeRequests::default();
    let (counts, body_for) = (requests.clone(), Arc::new(body_for));
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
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
                let header = String::from_utf8(header).unwrap().to_ascii_lowercase();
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
