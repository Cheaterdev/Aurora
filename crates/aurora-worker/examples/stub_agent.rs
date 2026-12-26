//! A stand-in for an agent, for the worker's tests. It prints `PROMPT:` and
//! the first line of standard input, the names (never the values) of the
//! `AURORA_*` variables it got as `ENV: <names>`, then does what its flags
//! say, in this order:
//!
//! * `--wait-first <f>` wait until file `f` exists (at most two minutes)
//! * `--lines <n>`       print `LINE <i>` n times on standard output
//! * `--err-lines <n>`   print `ERR <i>` n times on standard error
//! * `--line-ms <ms>`    wait between those lines (default 0)
//! * `--say <text>`      print the text on a line of standard output; may be
//!   given several times, printed in order
//! * `--echo-key`        print `KEY=<the run's key>`, to prove it is scrubbed
//! * `--wait-file <f>`   wait until file `f` exists (at most two minutes)
//! * `--sleep-ms <ms>`   wait this long
//! * `--done-file <f>`   write file `f`, to show the process got this far
//! * `--exit <code>`     exit with this code (default 0)
//! * `--keeps <file>`    behave like an agent with sessions: print `ARGS:` and
//!   `CWD:` and report a session (`forked-<run id>` for `--fork-session`, the
//!   resumed one for `--resume`, else `new-<run id>`); once `file` exists, a
//!   `--resume` fails as for a session that is gone

use std::io::{Read, Write};
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|at| args.get(at + 1))
            .cloned()
    };
    let number = |name: &str| flag(name).and_then(|v| v.parse::<u64>().ok());
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    let _ = writeln!(out, "PROMPT: {}", input.lines().next().unwrap_or(""));
    let mut names: Vec<String> = std::env::vars()
        .map(|(name, _)| name)
        .filter(|name| name.to_ascii_uppercase().starts_with("AURORA_"))
        .collect();
    names.sort();
    let _ = writeln!(out, "ENV: {}", names.join(","));
    let _ = out.flush();
    if let Some(gone) = flag("--keeps") {
        let _ = writeln!(out, "ARGS: {}", args.join("|"));
        let cwd = std::env::current_dir().unwrap_or_default();
        let _ = writeln!(out, "CWD: {}", cwd.display());
        let resumed = flag("--resume");
        if let Some(session) = &resumed
            && std::path::Path::new(&gone).exists()
        {
            let _ = writeln!(err, "No conversation found with session ID: {session}");
            std::process::exit(1);
        }
        let run = std::env::var("AURORA_RUN_ID").unwrap_or_default();
        let session = match resumed {
            _ if args.iter().any(|a| a == "--fork-session") => format!("forked-{run}"),
            Some(session) => session,
            None => format!("new-{run}"),
        };
        let _ = writeln!(out, "{{\"session_id\":\"{session}\"}}");
        let _ = out.flush();
    }
    if let Some(file) = flag("--wait-first") {
        wait_for(&file);
    }
    let pause = Duration::from_millis(number("--line-ms").unwrap_or(0));
    for i in 0..number("--lines").unwrap_or(0) {
        let _ = writeln!(out, "LINE {i}");
        let _ = out.flush();
        std::thread::sleep(pause);
    }
    for i in 0..number("--err-lines").unwrap_or(0) {
        // One write per line: standard error is unbuffered, and a line in
        // pieces would mix with standard output in the transcript.
        let _ = err.write_all(format!("ERR {i}\n").as_bytes());
        let _ = err.flush();
        std::thread::sleep(pause);
    }
    for pair in args.windows(2).filter(|pair| pair[0] == "--say") {
        let _ = writeln!(out, "{}", pair[1]);
        let _ = out.flush();
    }
    if args.iter().any(|a| a == "--echo-key") {
        let key = std::env::var("AURORA_API_KEY").unwrap_or_default();
        let _ = writeln!(out, "KEY={key}");
        let _ = out.flush();
    }
    if let Some(file) = flag("--wait-file") {
        wait_for(&file);
    }
    if let Some(ms) = number("--sleep-ms") {
        std::thread::sleep(Duration::from_millis(ms));
    }
    if let Some(file) = flag("--done-file") {
        let _ = std::fs::write(file, "done");
    }
    let code = flag("--exit").and_then(|v| v.parse().ok()).unwrap_or(0);
    std::process::exit(code);
}

fn wait_for(file: &str) {
    let began = Instant::now();
    while !std::path::Path::new(file).exists() && began.elapsed() < Duration::from_secs(120) {
        std::thread::sleep(Duration::from_millis(50));
    }
}
