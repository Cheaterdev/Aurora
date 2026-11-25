//! A minimal HTTP/1.1 client for Aurora's REST API (plain HTTP, one request
//! per connection, as `docs/extensions.md` allows), authenticated with the
//! extension key.

use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::config::Secret;

/// Longest wait for a `429`'s `Retry-After` inside one delivery; beyond it the
/// delivery is answered `503` so GitHub (or a person) repeats it later.
const MAX_INLINE_WAIT: u64 = 5;
const MAX_RATE_LIMIT_TRIES: u32 = 3;
const TIMEOUT: Duration = Duration::from_secs(30);

/// Why handling a delivery stopped.
#[derive(Debug)]
pub enum Fail {
    /// Aurora is unreachable, failing or rate limiting: worth repeating later.
    Retry {
        message: String,
        retry_after: Option<u64>,
    },
    /// Something that repeating will not fix (a missing permission, an
    /// unexpected answer).
    Fatal(String),
}

pub struct Reply {
    pub status: u16,
    pub body: Value,
}

impl Reply {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn error_text(&self) -> String {
        self.body["error"]
            .as_str()
            .map_or_else(|| format!("status {}", self.status), str::to_string)
    }
}

pub struct Aurora {
    addr: String,
    key: Secret,
}

impl Aurora {
    pub fn new(addr: &str, key: Secret) -> Aurora {
        Aurora {
            addr: addr.to_string(),
            key,
        }
    }

    /// One call. Transport errors, `5xx` and a `429` that outlasts the retries
    /// are [`Fail::Retry`]; every other status is returned for the caller.
    pub async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        request_id: Option<&str>,
    ) -> Result<Reply, Fail> {
        let mut tries = 0;
        loop {
            tries += 1;
            let (reply, retry_after) = self.once(method, path, body, request_id).await?;
            match reply.status {
                429 => {
                    let wait = retry_after.unwrap_or(1);
                    if tries >= MAX_RATE_LIMIT_TRIES || wait > MAX_INLINE_WAIT {
                        return Err(Fail::Retry {
                            message: "Aurora is rate limiting this extension".into(),
                            retry_after: Some(wait),
                        });
                    }
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                }
                500..=599 => {
                    return Err(Fail::Retry {
                        message: format!("Aurora answered {}", reply.status),
                        retry_after: retry_after.or(Some(30)),
                    });
                }
                _ => return Ok(reply),
            }
        }
    }

    /// Like [`Aurora::call`] but a non-2xx answer is an error naming the call.
    pub async fn ok(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        request_id: Option<&str>,
    ) -> Result<Value, Fail> {
        let reply = self.call(method, path, body, request_id).await?;
        if reply.ok() {
            Ok(reply.body)
        } else {
            Err(fatal(method, path, &reply))
        }
    }

    async fn once(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        request_id: Option<&str>,
    ) -> Result<(Reply, Option<u64>), Fail> {
        let down = |e: &dyn std::fmt::Display| Fail::Retry {
            message: format!("cannot reach Aurora at {}: {e}", self.addr),
            retry_after: Some(30),
        };
        let body = body.map(ToString::to_string).unwrap_or_default();
        let request_id = request_id
            .map(|id| format!("Idempotency-Key: {id}\r\n"))
            .unwrap_or_default();
        let request = format!(
            "{method} /api/v1{path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\
             Authorization: Bearer {}\r\n{request_id}\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            self.addr,
            self.key.expose(),
            body.len()
        );
        let exchange = async {
            let mut stream = TcpStream::connect(&self.addr).await?;
            stream.write_all(request.as_bytes()).await?;
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await?;
            Ok::<_, std::io::Error>(raw)
        };
        let raw = match tokio::time::timeout(TIMEOUT, exchange).await {
            Ok(Ok(raw)) => raw,
            Ok(Err(e)) => return Err(down(&e)),
            Err(_) => return Err(down(&"timed out")),
        };
        parse(&String::from_utf8_lossy(&raw)).ok_or_else(|| down(&"the answer was not HTTP"))
    }
}

/// An answer that repeating will not change, with what was asked.
pub fn fatal(method: &str, path: &str, reply: &Reply) -> Fail {
    Fail::Fatal(format!(
        "{method} {path}: {} {}",
        reply.status,
        reply.error_text()
    ))
}

fn parse(raw: &str) -> Option<(Reply, Option<u64>)> {
    let (head, text) = raw.split_once("\r\n\r\n")?;
    let status: u16 = head.split(' ').nth(1)?.parse().ok()?;
    let lower = head.to_ascii_lowercase();
    let retry_after = lower
        .lines()
        .find_map(|l| l.strip_prefix("retry-after:"))
        .and_then(|v| v.trim().parse().ok());
    let text = if lower.contains("transfer-encoding: chunked") {
        dechunk(text)
    } else {
        text.to_string()
    };
    let body = serde_json::from_str(text.trim()).unwrap_or(Value::Null);
    Some((Reply { status, body }, retry_after))
}

fn dechunk(mut text: &str) -> String {
    let mut out = String::new();
    while let Some((size, rest)) = text.split_once("\r\n") {
        let Ok(size) = usize::from_str_radix(size.trim(), 16) else {
            break;
        };
        if size == 0 || rest.len() < size {
            break;
        }
        // `size` counts bytes; stop if it would split a character.
        let Some(chunk) = rest.get(..size) else { break };
        out.push_str(chunk);
        text = rest[size..].strip_prefix("\r\n").unwrap_or(&rest[size..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_and_chunked_answers() {
        let plain = "HTTP/1.1 201 Created\r\nContent-Length: 8\r\n\r\n{\"a\": 1}";
        let (reply, _) = parse(plain).expect("parsed");
        assert_eq!((reply.status, reply.body["a"].as_i64()), (201, Some(1)));
        let chunked = "HTTP/1.1 429 Too Many\r\nRetry-After: 7\r\n\
                       Transfer-Encoding: chunked\r\n\r\n8\r\n{\"a\": 2}\r\n0\r\n\r\n";
        let (reply, retry) = parse(chunked).expect("parsed");
        assert_eq!(
            (reply.status, reply.body["a"].as_i64(), retry),
            (429, Some(2), Some(7))
        );
        assert!(parse("garbage").is_none());
    }
}
