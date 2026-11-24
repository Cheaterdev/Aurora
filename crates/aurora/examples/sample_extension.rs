//! A small extension that thanks the team when an issue reaches a completed
//! column. It shows the whole contract of `docs/extensions.md` with nothing but
//! HTTP: read your own events, acknowledge them, act with your key, and make
//! every command safe to repeat.
//!
//! It registers nothing: a person registers it (as the owner) with a manifest
//! like this one, and gives it the key that registration returns.
//!
//! ```json
//! {
//!   "name": "sample-thanks",
//!   "version": "1.0.0",
//!   "api_version": 1,
//!   "description": "Comments when an issue is completed.",
//!   "permissions": ["events.read", "issues.read", "comments.write"],
//!   "subscribes": ["issue.moved"]
//! }
//! ```
//!
//! Run it:
//!
//! ```text
//! AURORA_ADDR=127.0.0.1:8787 AURORA_EXTENSION_KEY=aur_... cargo run --example sample_extension
//! ```
//!
//! * `--once`  handle what is waiting, then exit (the default is to poll for ever)
//! * `--poll-ms <ms>`  the wait between polls (default 2000)
//!
//! Events are delivered at least once, so the same event can arrive again: the
//! comment is posted with a request id made from the event id, and the server
//! answers a repeat with the first result instead of commenting twice.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use serde_json::{Value, json};

struct Client {
    addr: String,
    key: String,
}

struct Reply {
    status: u16,
    body: Value,
}

impl Client {
    fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        request_id: Option<&str>,
    ) -> Result<Reply, String> {
        let body = body.map(ToString::to_string).unwrap_or_default();
        let request_id = request_id
            .map(|id| format!("Idempotency-Key: {id}\r\n"))
            .unwrap_or_default();
        let mut stream = TcpStream::connect(&self.addr).map_err(|e| e.to_string())?;
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .map_err(|e| e.to_string())?;
        let request = format!(
            "{method} /api/v1{path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\
             Authorization: Bearer {}\r\n{request_id}\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            self.addr,
            self.key,
            body.len()
        );
        stream
            .write_all(request.as_bytes())
            .map_err(|e| e.to_string())?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).map_err(|e| e.to_string())?;
        let raw = String::from_utf8_lossy(&raw).into_owned();
        let (head, text) = raw.split_once("\r\n\r\n").ok_or("no response")?;
        let status = head
            .split(' ')
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or("bad status line")?;
        let text = if head
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked")
        {
            dechunk(text)
        } else {
            text.to_string()
        };
        Ok(Reply {
            status,
            body: serde_json::from_str(text.trim()).unwrap_or(Value::Null),
        })
    }

    fn ok(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        id: Option<&str>,
    ) -> Result<Value, String> {
        let reply = self.call(method, path, body, id)?;
        if (200..300).contains(&reply.status) {
            Ok(reply.body)
        } else {
            Err(format!("{method} {path}: {} {}", reply.status, reply.body))
        }
    }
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
        out.push_str(&rest[..size]);
        text = rest[size..].strip_prefix("\r\n").unwrap_or(&rest[size..]);
    }
    out
}

/// Whether column `column_id` of `project` is a completed one.
fn is_completed(client: &Client, project: &str, column_id: i64) -> Result<bool, String> {
    let columns = client.ok("GET", &format!("/projects/{project}/columns"), None, None)?;
    Ok(columns
        .as_array()
        .into_iter()
        .flatten()
        .any(|c| c["id"] == column_id && c["state_type"] == "completed"))
}

/// The number of the issue with this id among the project's completed issues.
fn number_of(client: &Client, project: &str, issue_id: i64) -> Result<Option<i64>, String> {
    let issues = client.ok(
        "GET",
        &format!("/projects/{project}/issues?state_type=completed&limit=200"),
        None,
        None,
    )?;
    Ok(issues["issues"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|i| i["id"] == issue_id)
        .and_then(|i| i["number"].as_i64()))
}

fn handle(client: &Client, event: &Value) -> Result<(), String> {
    if event["kind"] != "issue.moved" {
        return Ok(());
    }
    let (Some(project), Some(issue_id), Some(to)) = (
        event["project"].as_str(),
        event["subject"]["id"].as_i64(),
        event["payload"]["to"]["column_id"].as_i64(),
    ) else {
        return Ok(());
    };
    if !is_completed(client, project, to)? {
        return Ok(());
    }
    let Some(number) = number_of(client, project, issue_id)? else {
        // Moved on again before we looked; nothing to thank for.
        return Ok(());
    };
    let event_id = event["id"].as_i64().unwrap_or_default();
    client.ok(
        "POST",
        &format!("/projects/{project}/issues/{number}/comments"),
        Some(&json!({ "body": "Completed. Thank you!" })),
        // The same event always produces the same request id.
        Some(&format!("sample-thanks-{event_id}")),
    )?;
    println!("commented on {project}-{number} (event {event_id})");
    Ok(())
}

/// Reads and handles every waiting event, acknowledging as it goes. Returns
/// how many events were handled.
fn drain(client: &Client) -> Result<usize, String> {
    let mut handled = 0;
    loop {
        let page = client.ok("GET", "/extensions/self/events?limit=100", None, None)?;
        let events = page["events"].as_array().cloned().unwrap_or_default();
        for event in &events {
            handle(client, event)?;
            handled += 1;
        }
        // `through` also passes the events this extension is not sent, so the
        // cursor does not stall behind them.
        if let Some(through) = page["through"].as_i64() {
            client.ok(
                "POST",
                "/extensions/self/ack",
                Some(&json!({ "up_to": through })),
                None,
            )?;
        }
        if page["more"] != true {
            return Ok(handled);
        }
    }
}

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let once = args.iter().any(|a| a == "--once");
    let poll_ms: u64 = args
        .iter()
        .position(|a| a == "--poll-ms")
        .and_then(|at| args.get(at + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(2000);
    let client = Client {
        addr: std::env::var("AURORA_ADDR").map_err(|_| "set AURORA_ADDR (host:port)")?,
        key: std::env::var("AURORA_EXTENSION_KEY").map_err(|_| "set AURORA_EXTENSION_KEY")?,
    };
    let me = client.ok("GET", "/extensions/self", None, None)?;
    println!(
        "running as {} {} (api version {})",
        me["extension"]["name"], me["extension"]["version"], me["api_version"]
    );
    loop {
        let handled = drain(&client)?;
        if once {
            println!("handled {handled} events");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(poll_ms));
    }
}
