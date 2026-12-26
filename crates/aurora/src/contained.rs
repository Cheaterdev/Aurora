//! One command run to its end the way completion checks and validation runs
//! need it: contained like an agent's process, killed whole on the time limit
//! or when told to stop, keeping the end of its output.

use std::future::Future;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::watch;

use crate::runner::{self, SharedTail, Tail};

const READER_GRACE: Duration = Duration::from_secs(2);

pub(crate) enum End {
    NotStarted(String),
    Exited(std::io::Result<ExitStatus>),
    TimedOut,
    Stopped,
}

pub(crate) struct Finished {
    pub end: End,
    pub tail: String,
    pub truncated: bool,
}

/// The server's environment without its own `AURORA_` settings.
pub(crate) fn inherit_env(command: &mut Command) {
    command.env_clear();
    for (name, value) in std::env::vars_os() {
        if !name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("AURORA_")
        {
            command.env(name, value);
        }
    }
}

/// Runs `command` (program, arguments, folder and environment set by the
/// caller) with no input. `started` is awaited with the process id once the
/// process exists.
pub(crate) async fn run<F: Future<Output = ()>>(
    command: Command,
    limit: Duration,
    stop: &mut watch::Receiver<bool>,
    tail_bytes: usize,
    started: impl FnOnce(u32) -> F,
) -> Finished {
    run_with_input(command, None, limit, stop, tail_bytes, started).await
}

/// [`run`] with `input` written to the program's standard input, then closed.
pub(crate) async fn run_with_input<F: Future<Output = ()>>(
    mut command: Command,
    input: Option<String>,
    limit: Duration,
    stop: &mut watch::Receiver<bool>,
    tail_bytes: usize,
    started: impl FnOnce(u32) -> F,
) -> Finished {
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    runner::prepare_command(&mut command);
    let (mut child, contained) = match runner::spawn_contained(&mut command) {
        Ok(spawned) => spawned,
        Err(err) => {
            return Finished {
                end: End::NotStarted(format!("could not start it: {err}")),
                tail: String::new(),
                truncated: false,
            };
        }
    };
    let pid = child.id().unwrap_or(0);
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        // In a task: a program that does not read must not stop the time limit.
        tokio::spawn(async move {
            let _ = stdin.write_all(input.as_bytes()).await;
            let _ = stdin.shutdown().await;
        });
    }

    let tail: SharedTail = Arc::new(Mutex::new(Tail::new(tail_bytes)));
    let mut readers = Vec::new();
    if let Some(out) = child.stdout.take() {
        readers.push(tokio::spawn(runner::pump(out, tail.clone(), None, None)));
    }
    if let Some(err) = child.stderr.take() {
        readers.push(tokio::spawn(runner::pump(err, tail.clone(), None, None)));
    }
    started(pid).await;

    let end = tokio::select! {
        status = child.wait() => End::Exited(status),
        () = tokio::time::sleep(limit) => End::TimedOut,
        _ = stop.wait_for(|stopping| *stopping) => End::Stopped,
    };
    match &end {
        End::Exited(_) => contained.release(),
        _ => {
            contained.kill(pid).await;
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
    let progress = || {
        tail.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .seen()
    };
    runner::drain(readers, progress, READER_GRACE).await;
    let (tail, truncated) = tail
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .finish();
    Finished {
        end,
        tail,
        truncated,
    }
}
