//! A tiny stand-in for a coding agent, used by the runner's tests.
//!
//! It reads standard input to the end and prints it, then the names (never
//! the values) of the `AURORA_*` variables it got, the issue and run id, its
//! arguments and working folder. Flags, in any order:
//!
//! * `--sleep <seconds>`  wait (fractions allowed) after printing
//! * `--exit <code>`      exit with this code
//! * `--flood <bytes>`    write that many bytes of filler, then `TAIL-MARKER`
//! * `--comment <text>`   call the server's MCP `add_comment` tool on
//!   `AURORA_ISSUE` with `AURORA_API_KEY`, to prove the per-run key works
//! * `--touch <file>`     write a small file (relative to the working folder)
//! * `--copy <path>`      copy the file at `path` into the working folder,
//!   under its own name
//! * `--triage <folder>`  call the MCP `triage_issue` tool with the arguments in
//!   `<folder>/<AURORA_ISSUE>.json`, after waiting its `sleep_seconds`; do
//!   nothing when there is no such file or nothing else in it
//! * `--calls <folder>`   make the MCP calls listed in
//!   `<folder>/<AURORA_ISSUE>.json` as `[{"tool": ..., "arguments": {...}}]`,
//!   in order, printing `CALL <tool>: <result>` for each
//! * `--commit`           `git add -A` and `git commit --allow-empty` in the
//!   working folder, with the repository's own identity configuration
//! * `--print-cwd`        print `PRINT-CWD: <working folder>`
//! * `--print-lines <n>`  print `LINE <i>` n times on standard output, flushing
//!   each, waiting `--line-ms` between them
//! * `--stderr-lines <n>` the same on standard error, as `ERR <i>`
//! * `--stderr <text>`    print one line of text on standard error
//! * `--say <text>`       print one line of text on standard output
//! * `--line-ms <ms>`     the wait between lines of the flags above (default 0)
//! * `--sleep-ms <ms>`    wait this long right here
//! * `--wait-file <file>` wait right here until the file exists (at most a
//!   minute), so a test decides when the output goes on
//! * `--spawn-child <s>`  start a child process of this program that sleeps
//!   that many seconds with no pipes, and print `CHILD-PID: <pid>`
//! * `--echo-key`         print `KEY=<the API key>`, so a test can prove the
//!   transcript scrubs it (otherwise it never prints the key)
//!
//! * `--cost <usd>`       print one line reporting a running total cost, flushed
//! * `--report <in>,<out>,<usd>`  print the final result line with usage
//!
//! * `--session-store <dir>`  behave like an agent that keeps sessions in that
//!   folder: it reports a session as `{"type":"system","subtype":"init",
//!   "session_id":"fake-session-<run id>"}` and remembers it as a file; when the
//!   runner adds `--resume <session>` it reports that session if the file exists
//!   and otherwise prints `No conversation found with session ID: <session>` on
//!   standard error and exits with code 1, like the real program does; with
//!   `--fork-session` as well it reports `forked-session-<run id>` instead
//! * `--session-id <id>`  report this session id instead of the run's
//!
//! It never prints the key unless asked to with `--echo-key`.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

/// What `--triage` does for one card: nothing when there is no file for it.
fn triage(folder: &str) -> Result<String, String> {
    let issue = std::env::var("AURORA_ISSUE").map_err(|_| "no AURORA_ISSUE")?;
    let file = std::path::Path::new(folder).join(format!("{issue}.json"));
    let Ok(text) = std::fs::read_to_string(file) else {
        return Ok("nothing".to_string());
    };
    let mut answer: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let map = answer.as_object_mut().ok_or("not an object")?;
    if let Some(seconds) = map.remove("sleep_seconds").and_then(|v| v.as_f64()) {
        std::thread::sleep(Duration::from_secs_f64(seconds));
    }
    if map.is_empty() {
        return Ok("nothing".to_string());
    }
    map.insert("issue".into(), issue.into());
    mcp_call("triage_issue", answer)
}

/// What `--calls` does for one card: nothing when there is no file for it.
fn calls(folder: &str) -> Result<(), String> {
    let issue = std::env::var("AURORA_ISSUE").map_err(|_| "no AURORA_ISSUE")?;
    let file = std::path::Path::new(folder).join(format!("{issue}.json"));
    let Ok(text) = std::fs::read_to_string(file) else {
        return Ok(());
    };
    let list: Vec<serde_json::Value> = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    for call in list {
        let tool = call["tool"].as_str().ok_or("a call without a tool")?;
        let mut arguments = call["arguments"].clone();
        let map = arguments
            .as_object_mut()
            .ok_or("arguments: not an object")?;
        // A call that names a project, as the idea tools do, is not about the card.
        if !map.contains_key("project") && !map.contains_key("issue") {
            map.insert("issue".into(), issue.clone().into());
        }
        println!("CALL {tool}: {}", mcp_call(tool, arguments)?);
    }
    Ok(())
}

fn mcp_comment(text: &str) -> Result<String, String> {
    let issue = std::env::var("AURORA_ISSUE").map_err(|_| "no AURORA_ISSUE")?;
    mcp_call(
        "add_comment",
        serde_json::json!({"issue": issue, "body": text}),
    )
}

fn mcp_call(tool: &str, arguments: serde_json::Value) -> Result<String, String> {
    let url = std::env::var("AURORA_MCP_URL").map_err(|_| "no AURORA_MCP_URL")?;
    let key = std::env::var("AURORA_API_KEY").map_err(|_| "no AURORA_API_KEY")?;
    let rest = url.strip_prefix("http://").ok_or("not an http url")?;
    let (host, path) = rest.split_once('/').ok_or("no path")?;
    let body = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": tool, "arguments": arguments}
    })
    .to_string();
    let mut stream = TcpStream::connect(host).map_err(|e| e.to_string())?;
    let request = format!(
        "POST /{path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\
         Authorization: Bearer {key}\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| e.to_string())?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).map_err(|e| e.to_string())?;
    let status = raw.split(' ').nth(1).unwrap_or("?").to_string();
    let isolated = raw.split("\r\n\r\n").nth(1).unwrap_or("");
    Ok(format!(
        "http {status} error={}",
        isolated.contains("\"isError\":true") || status != "200"
    ))
}

fn commit() -> String {
    let run = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .output()
            .map_err(|e| e.to_string())
            .and_then(|out| {
                if out.status.success() {
                    Ok(())
                } else {
                    Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
                }
            })
    };
    match run(&["add", "-A"])
        .and_then(|()| run(&["commit", "-q", "--allow-empty", "-m", "fake agent"]))
    {
        Ok(()) => "ok".to_string(),
        Err(why) => format!("failed: {why}"),
    }
}

/// The reply is every line of the message that starts with `FAKE-SAY: `,
/// followed by the arguments it got and the `AURORA_*` variables it can see.
fn judge(args: &[String], input: &str) {
    let mut reply: Vec<String> = input
        .lines()
        .filter_map(|line| {
            line.trim_start_matches(['>', ' '])
                .strip_prefix("FAKE-SAY: ")
        })
        .map(str::to_string)
        .collect();
    reply.push(format!("ARGS: {}", args.join("|")));
    let seen: Vec<String> = std::env::vars()
        .map(|(name, _)| name)
        .filter(|name| name.starts_with("AURORA_"))
        .collect();
    reply.push(format!("ENV: [{}]", seen.join(",")));
    println!(
        "{}",
        serde_json::json!({"type": "result", "subtype": "success", "result": reply.join("\n"),
                           "total_cost_usd": 0.01})
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    // Called as a model that can only reply (the coordinator's calls).
    if args.iter().any(|a| a == "--strict-mcp-config") {
        judge(&args, &input);
        return;
    }
    // A replayed session is only its recorded lines.
    if !args.iter().any(|a| a == "--replay") {
        println!("STDIN-BEGIN\n{input}\nSTDIN-END");
        let mut names: Vec<String> = std::env::vars()
            .map(|(name, _)| name)
            .filter(|name| name.starts_with("AURORA_"))
            .collect();
        names.sort();
        println!("ENV: {}", names.join(","));
        for name in [
            "AURORA_ISSUE",
            "AURORA_RUN_ID",
            "AURORA_TRIGGER",
            "AURORA_PROJECT",
            "AURORA_URL",
            "AURORA_WORKDIR",
            "AURORA_BRANCH",
        ] {
            println!("{name}={}", std::env::var(name).unwrap_or_default());
        }
        println!("ARGS: {}", args.join("|"));
        println!(
            "CWD: {}",
            std::env::current_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        );
        let _ = std::io::stdout().flush();
    }
    // Like a real agent, it works in its working copy wherever it was started.
    if let Ok(copy) = std::env::var("AURORA_WORKDIR") {
        let _ = std::env::set_current_dir(copy);
    }

    let option = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|at| args.get(at + 1))
            .cloned()
    };
    if let Some(store) = option("--session-store") {
        let session = match option("--resume") {
            Some(session) => {
                if !std::path::Path::new(&store).join(&session).exists() {
                    eprintln!("No conversation found with session ID: {session}");
                    std::process::exit(1);
                }
                if args.iter().any(|a| a == "--fork-session") {
                    let fork = format!(
                        "forked-session-{}",
                        std::env::var("AURORA_RUN_ID").unwrap_or_default()
                    );
                    let _ = std::fs::write(std::path::Path::new(&store).join(&fork), "kept\n");
                    fork
                } else {
                    session
                }
            }
            None => {
                let session = option("--session-id").unwrap_or_else(|| {
                    format!(
                        "fake-session-{}",
                        std::env::var("AURORA_RUN_ID").unwrap_or_default()
                    )
                });
                let _ = std::fs::create_dir_all(&store);
                let _ = std::fs::write(std::path::Path::new(&store).join(&session), "kept\n");
                session
            }
        };
        println!("{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"{session}\"}}");
        let _ = std::io::stdout().flush();
    }

    let mut at = 0;
    let mut code = 0;
    let mut line_ms: u64 = 0;
    while at < args.len() {
        let value = args.get(at + 1).cloned().unwrap_or_default();
        match args[at].as_str() {
            "--session-store" | "--session-id" | "--resume" => {}
            "--line-ms" => line_ms = value.parse().unwrap_or(0),
            "--sleep-ms" => {
                std::thread::sleep(Duration::from_millis(value.parse().unwrap_or(0)));
            }
            "--wait-file" => {
                let started = std::time::Instant::now();
                while !std::path::Path::new(&value).exists()
                    && started.elapsed() < Duration::from_secs(60)
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            "--print-lines" => {
                for n in 1..=value.parse::<u64>().unwrap_or(0) {
                    println!("LINE {n}");
                    let _ = std::io::stdout().flush();
                    std::thread::sleep(Duration::from_millis(line_ms));
                }
            }
            "--stderr-lines" => {
                for n in 1..=value.parse::<u64>().unwrap_or(0) {
                    eprintln!("ERR {n}");
                    std::thread::sleep(Duration::from_millis(line_ms));
                }
            }
            "--cost" => {
                println!("{{\"total_cost_usd\":{value}}}");
                let _ = std::io::stdout().flush();
            }
            "--report" => {
                let mut parts = value.split(',');
                let input = parts.next().unwrap_or("0");
                let output = parts.next().unwrap_or("0");
                let usd = parts.next().unwrap_or("0");
                println!(
                    "{{\"type\":\"result\",\"subtype\":\"success\",\"total_cost_usd\":{usd},\"duration_ms\":123,\"usage\":{{\"input_tokens\":{input},\"output_tokens\":{output}}}}}"
                );
                let _ = std::io::stdout().flush();
            }
            "--stderr" => eprintln!("{value}"),
            // Prints a file line by line, `--line-ms` apart: a recorded session.
            "--replay" => {
                for line in std::fs::read_to_string(&value).unwrap_or_default().lines() {
                    println!("{line}");
                    let _ = std::io::stdout().flush();
                    std::thread::sleep(Duration::from_millis(line_ms));
                }
            }
            "--say" => {
                println!("{value}");
                let _ = std::io::stdout().flush();
            }
            "--spawn-child" => {
                let seconds: f64 = value.parse().unwrap_or(30.0);
                let child = std::env::current_exe().ok().and_then(|exe| {
                    std::process::Command::new(exe)
                        .args(["--sleep", &seconds.to_string()])
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                        .ok()
                });
                match child {
                    Some(child) => println!("CHILD-PID: {}", child.id()),
                    None => println!("CHILD-FAILED"),
                }
                let _ = std::io::stdout().flush();
            }
            "--echo-key" => {
                println!(
                    "KEY={}",
                    std::env::var("AURORA_API_KEY").unwrap_or_default()
                );
                let _ = std::io::stdout().flush();
                at += 1;
                continue;
            }
            "--sleep" => {
                let seconds: f64 = value.parse().unwrap_or(0.0);
                std::thread::sleep(Duration::from_secs_f64(seconds));
            }
            "--exit" => code = value.parse().unwrap_or(1),
            "--flood" => {
                let total: usize = value.parse().unwrap_or(0);
                let line = "x".repeat(99) + "\n";
                let mut out = std::io::stdout();
                let mut written = 0;
                while written < total {
                    let _ = out.write_all(line.as_bytes());
                    written += line.len();
                }
                let _ = writeln!(out, "TAIL-MARKER");
                let _ = out.flush();
            }
            "--comment" => match mcp_comment(&value) {
                Ok(result) => println!("COMMENT: {result}"),
                Err(why) => println!("COMMENT-FAILED: {why}"),
            },
            "--triage" => match triage(&value) {
                Ok(result) => println!("TRIAGE: {result}"),
                Err(why) => println!("TRIAGE-FAILED: {why}"),
            },
            "--calls" => {
                if let Err(why) = calls(&value) {
                    println!("CALLS-FAILED: {why}");
                }
            }
            "--touch" => match std::fs::write(&value, "written by the fake agent\n") {
                Ok(()) => println!("TOUCHED: {value}"),
                Err(why) => println!("TOUCH-FAILED: {why}"),
            },
            "--copy" => {
                let source = std::path::Path::new(&value);
                let copied = source
                    .file_name()
                    .ok_or_else(|| "no file name".to_string())
                    .and_then(|name| std::fs::copy(source, name).map_err(|e| e.to_string()));
                match copied {
                    Ok(_) => println!("COPIED: {value}"),
                    Err(why) => println!("COPY-FAILED: {why}"),
                }
            }
            "--commit" => {
                println!("COMMIT: {}", commit());
                at += 1;
                continue;
            }
            "--print-cwd" => {
                println!(
                    "PRINT-CWD: {}",
                    std::env::current_dir()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default()
                );
                at += 1;
                continue;
            }
            _ => {
                at += 1;
                continue;
            }
        }
        at += 2;
    }
    let _ = std::io::stdout().flush();
    std::process::exit(code);
}
