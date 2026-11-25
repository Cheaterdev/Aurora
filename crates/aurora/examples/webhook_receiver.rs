//! A tiny local receiver for webhook deliveries, to try the Webhooks page with
//! real traffic. It prints the headers and the body of every request, checks
//! the signature and the timestamp with the same function the server's tests
//! use, notes a delivery id it has seen before, and answers `200` (or `401`
//! when a secret is given and the check fails, so the log shows a failed try).
//!
//! Start the server with `--webhook-allow-host 127.0.0.1` (the receiver is on
//! this machine, which webhooks refuse otherwise), make a webhook with the URL
//! `http://127.0.0.1:9000/` and press Ping on the page. Then:
//!
//! ```text
//! AURORA_WEBHOOK_SECRET=whsec_... cargo run --example webhook_receiver
//! ```
//!
//! * `--port <n>`  the port to listen on (default 9000)
//! * `--status <code>`  answer this status instead of `200`, to see failed
//!   tries and retries in the log (for example `--status 500`)
//!
//! Without `AURORA_WEBHOOK_SECRET` nothing is verified. The secret is read from
//! the environment and never printed. It listens on 127.0.0.1 only.

use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use aurora::webhooks::signing;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// The most a request may be before it is refused.
const MAX_REQUEST: usize = 1024 * 1024;
/// How far the timestamp may be from this machine's clock.
const TOLERANCE_SECS: i64 = 300;

struct Request {
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> &str {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map_or("", |(_, v)| v.as_str())
    }
}

async fn read_request(stream: &mut TcpStream) -> Option<Request> {
    let mut raw = Vec::new();
    let mut chunk = [0_u8; 4096];
    let split = loop {
        if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 || raw.len() > MAX_REQUEST {
            return None;
        }
        raw.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let headers: Vec<(String, String)> = head
        .split("\r\n")
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    let length: usize = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    if length > MAX_REQUEST {
        return None;
    }
    let mut body = raw[split + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(length);
    Some(Request { headers, body })
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

async fn handle(
    mut stream: TcpStream,
    secret: Option<&str>,
    status: u16,
    seen: &mut HashSet<String>,
) {
    let Some(request) = read_request(&mut stream).await else {
        return;
    };
    println!("--- delivery ---");
    for (name, value) in &request.headers {
        // The signature is public information; nothing printed here is secret.
        println!("{name}: {value}");
    }
    println!("{}", String::from_utf8_lossy(&request.body));
    let delivery = request.header("x-aurora-delivery").to_string();
    if !delivery.is_empty() && !seen.insert(delivery.clone()) {
        println!("note: delivery {delivery} was seen before; a real receiver would skip the work");
    }
    let mut answer = status;
    match secret {
        Some(secret) => {
            let checked = signing::verify(
                secret,
                request.header("x-aurora-timestamp"),
                request.header("x-aurora-signature"),
                &request.body,
                now_secs(),
                TOLERANCE_SECS,
            );
            match checked {
                Ok(()) => println!("signature: ok"),
                Err(why) => {
                    println!("signature: REFUSED ({why:?})");
                    answer = 401;
                }
            }
        }
        None => println!("signature: not checked (no AURORA_WEBHOOK_SECRET)"),
    }
    let reply =
        format!("HTTP/1.1 {answer} Reply\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let _ = stream.write_all(reply.as_bytes()).await;
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let mut port: u16 = 9000;
    let mut status: u16 = 200;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => port = args.next().and_then(|v| v.parse().ok()).unwrap_or(port),
            "--status" => status = args.next().and_then(|v| v.parse().ok()).unwrap_or(status),
            other => {
                eprintln!("unknown argument {other}; use --port <n> or --status <code>");
                std::process::exit(2);
            }
        }
    }
    let secret = std::env::var("AURORA_WEBHOOK_SECRET")
        .ok()
        .filter(|s| !s.is_empty());
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    println!("listening on http://127.0.0.1:{port}/ (answering {status})");
    let mut seen = HashSet::new();
    loop {
        let (stream, _) = listener.accept().await?;
        // One at a time is enough here; a client that stalls must not block the rest.
        let work = handle(stream, secret.as_deref(), status, &mut seen);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), work).await;
    }
}
