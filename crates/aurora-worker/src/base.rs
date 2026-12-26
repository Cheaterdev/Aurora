//! One claimed build of a team's base: a session that reads a checkout of the
//! project and ends with the map, held in a folder that stays so later runs
//! can start from it. It goes like a run ([`crate::job`]), with a checkout
//! that is removed before the end is reported instead of a working copy, and
//! no key. The server reads what the program printed.
//!
//! Layout under the working folder: `base-folders/<name>` keeps the sessions,
//! `checkouts/<KEY>/bases/<build id>` is the checkout, `base-runs/runs/<id>`
//! the build's files.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aurora_exec::capture::drain;
use aurora_exec::git::Git;
use aurora_exec::platform;
use aurora_exec::spawn::{self, McpConfig, Spec};
use aurora_exec::vcs::{Provider, RevisionId, Source};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::copies;
use crate::job::{KILL_WAIT, READER_GRACE, Reporter, SYNC_TIMEOUT, pump, send_output, sleep_until};
use crate::log::Log;
use crate::output::{Feed, Spool, Stream};
use crate::run::{OUTPUT_FILE, Shared, Stop};

struct BuildSpec {
    build_id: i64,
    project: String,
    command: String,
    args: Vec<String>,
    mcp: Option<(String, Vec<String>)>,
    message: String,
    where_note: String,
    folder: String,
    clone_url: String,
    base_branch: Option<String>,
    server_url: String,
    limit: Option<Duration>,
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

impl BuildSpec {
    fn read(offer: &Value) -> Result<BuildSpec, String> {
        let text = |name: &str| {
            offer[name]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("the build's spec has no {name}"))
        };
        let seconds = |name: &str| {
            offer[name]
                .as_i64()
                .and_then(|s| u64::try_from(s).ok())
                .filter(|s| *s > 0)
                .map(Duration::from_secs)
        };
        let limit = match (seconds("timeout_seconds"), seconds("max_run_seconds")) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let folder = text("folder")?;
        // It names a folder of this machine, so nothing from the server can
        // reach outside the working folder.
        if folder.is_empty() || !folder.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
            return Err(format!("{folder:?} is not the name of a base's folder"));
        }
        Ok(BuildSpec {
            build_id: offer["build_id"]
                .as_i64()
                .ok_or("the build's spec has no build_id")?,
            project: text("project")?,
            command: text("command")?,
            args: strings(&offer["args"]),
            mcp: offer["mcp"]["text"]
                .as_str()
                .map(|text| (text.to_string(), strings(&offer["mcp"]["args"]))),
            message: text("message")?,
            where_note: text("where_note")?,
            folder,
            clone_url: text("clone_url")?,
            base_branch: offer["base_branch"].as_str().map(str::to_string),
            server_url: text("server_url")?,
            limit,
        })
    }
}

/// Runs one claimed build; `stop` and `watch` as for a run.
pub(crate) async fn run(
    shared: Arc<Shared>,
    work_dir: PathBuf,
    tool_path: Option<String>,
    offer: Value,
    stop: Arc<watch::Sender<Stop>>,
    mut watch: watch::Receiver<Stop>,
) {
    let reporter = Reporter {
        shared,
        kind: "build",
        id: offer["build_id"].as_i64().unwrap_or_default(),
        lease_id: offer["lease_id"].as_str().unwrap_or_default().to_string(),
        stop,
    };
    let spec = match BuildSpec::read(&offer) {
        Ok(spec) => spec,
        Err(why) => {
            reporter.log(&why);
            reporter
                .finish(json!({"end": "not_started", "error": why}))
                .await;
            return;
        }
    };
    reporter.log(&format!("claimed (a base in {})", spec.project));
    let (repo, checkout, commit) = match check_out(&work_dir, &spec).await {
        Ok(made) => made,
        Err(why) => {
            reporter.log(&why);
            reporter
                .finish(json!({"end": "working_copy_failed", "error": why}))
                .await;
            return;
        }
    };
    let report = converse(
        &reporter, &work_dir, tool_path, &spec, &checkout, &commit, &mut watch,
    )
    .await;
    // Before the end is reported, so an ended build has no checkout.
    discard(&reporter.shared.log, &repo, &checkout).await;
    if let Some(body) = report {
        reporter.finish(body).await;
    }
}

/// The project's current commit, checked out: the clone, the checkout and the
/// commit.
async fn check_out(
    work_dir: &Path,
    spec: &BuildSpec,
) -> Result<(PathBuf, PathBuf, String), String> {
    let repo = copies::clone_dir(work_dir, &spec.project)?;
    // Only a numbered folder under one named `bases` is taken for a checkout.
    let checkout = work_dir
        .join("checkouts")
        .join(&spec.project)
        .join("bases")
        .join(spec.build_id.to_string());
    let remote = Source::Remote {
        url: spec.clone_url.clone(),
        cache: repo.clone(),
    };
    let sync = Git::system().with_timeout(SYNC_TIMEOUT);
    sync.fetch(&remote, None, sync.timeout())
        .await
        .map_err(|why| {
            format!(
                "could not clone or fetch {}: {}",
                spec.clone_url, why.message
            )
        })?;
    let git = Git::system();
    let commit = git
        .current_commit(&repo, spec.base_branch.as_deref())
        .await
        .map_err(|why| format!("could not read the clone: {why}"))?;
    let revision = RevisionId::new(commit.clone()).map_err(|err| err.message)?;
    git.checkout(&repo, &checkout, &revision, git.timeout())
        .await
        .map_err(|err| format!("could not check out the project: {}", err.message))?;
    Ok((repo, checkout, commit))
}

async fn discard(log: &Log, repo: &Path, checkout: &Path) {
    let git = Git::system();
    if let Err(err) = git.discard(repo, checkout, git.timeout()).await {
        log.line(&format!(
            "could not remove a base build's checkout: {}",
            err.message
        ));
    }
}

/// The checkouts a worker that died left, as (clone, checkout). Call before
/// this worker holds a build.
pub(crate) fn leftovers(work_dir: &Path) -> Vec<(PathBuf, PathBuf)> {
    let Ok(projects) = std::fs::read_dir(work_dir.join("checkouts")) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for project in projects.flatten() {
        let Ok(repo) = copies::clone_dir(work_dir, &project.file_name().to_string_lossy()) else {
            continue;
        };
        let checkouts = std::fs::read_dir(project.path().join("bases"));
        for checkout in checkouts.into_iter().flatten().flatten() {
            found.push((repo.clone(), checkout.path()));
        }
    }
    found
}

pub(crate) async fn remove_leftovers(log: Log, found: Vec<(PathBuf, PathBuf)>) {
    for (repo, checkout) in found {
        discard(&log, &repo, &checkout).await;
    }
}

/// Runs the program to its end; the `finish` report, or `None` when nothing
/// is to be reported (the lease is lost).
async fn converse(
    reporter: &Reporter,
    work_dir: &Path,
    tool_path: Option<String>,
    spec: &BuildSpec,
    checkout: &Path,
    commit: &str,
    watch: &mut watch::Receiver<Stop>,
) -> Option<Value> {
    let early = *watch.borrow();
    if early != Stop::No {
        return (early == Stop::Cancel).then(|| json!({"end": "canceled"}));
    }
    let message = format!(
        "{}{}",
        spec.message,
        spec.where_note
            .replace("{commit}", commit)
            .replace("{checkout}", &checkout.display().to_string())
    );
    let command = tool_path.unwrap_or_else(|| spec.command.clone());
    let folder = work_dir.join("base-folders").join(&spec.folder);
    let data_dir = work_dir.join("base-runs");
    let prepared = spawn::prepare(&Spec {
        run_id: spec.build_id,
        issue: "",
        project: &spec.project,
        reason: "manual",
        message: &message,
        command: &command,
        args: &spec.args,
        work_dir: None,
        worktree: Some((checkout, "")),
        context_dir: Some(&folder),
        build: None,
        extra_args: &[],
        mcp: spec.mcp.as_ref().map(|(text, args)| McpConfig {
            text,
            args: args.as_slice(),
        }),
        data_dir: &data_dir,
        base_url: &spec.server_url,
        key: "",
    });
    let not_started = |why: String| {
        reporter.log(&format!("could not start: {why}"));
        Some(json!({"end": "not_started", "error": why}))
    };
    let spawn::Prepared { mut command, stdin } = match prepared {
        Ok(prepared) => prepared,
        Err(why) => return not_started(why),
    };
    let (mut child, contained) = match platform::spawn(&mut command) {
        Ok(spawned) => spawned,
        Err(err) => return not_started(format!("could not start {}: {err}", spec.command)),
    };
    let pid = child.id().unwrap_or(0);
    reporter.log(&format!("started, pid {pid}"));
    if let (Some(mut pipe), Some(text)) = (child.stdin.take(), stdin) {
        tokio::spawn(async move {
            let _ = pipe.write_all(text.as_bytes()).await;
            let _ = pipe.shutdown().await;
        });
    }
    let output = spawn::run_dir(&data_dir, spec.build_id).join(OUTPUT_FILE);
    let spool = match Spool::create(&output) {
        Ok(spool) => Arc::new(Mutex::new(spool)),
        Err(err) => {
            contained.kill(pid).await;
            let _ = child.wait().await;
            return not_started(format!("could not write the output file: {err}"));
        }
    };
    let mut readers = Vec::new();
    let read = Arc::new(AtomicU64::new(0));
    if let Some(out) = child.stdout.take() {
        readers.push(tokio::spawn(pump(
            out,
            Feed::new(Stream::Out, ""),
            spool.clone(),
            read.clone(),
        )));
    }
    if let Some(err) = child.stderr.take() {
        readers.push(tokio::spawn(pump(
            err,
            Feed::new(Stream::Err, ""),
            spool.clone(),
            read.clone(),
        )));
    }
    let (closed, closed_watch) = watch::channel(false);
    let started = json!({"commit": commit, "folder": folder.display().to_string()});
    let sender = send_output(
        reporter,
        started,
        spool.clone(),
        closed_watch,
        watch.clone(),
    );
    tokio::pin!(sender);
    let mut sent = None;

    let deadline = spec.limit.map(|limit| Instant::now() + limit);
    let (ended, code) = loop {
        match *watch.borrow_and_update() {
            Stop::Cancel => break ("canceled", None),
            Stop::Abandon => break ("abandoned", None),
            Stop::No => {}
        }
        tokio::select! {
            status = child.wait() => break ("exited", status.ok().and_then(|s| s.code())),
            () = sleep_until(deadline) => break ("timed_out", None),
            changed = watch.changed() => if changed.is_err() { break ("abandoned", None) },
            done = &mut sender, if sent.is_none() => sent = Some(done),
        }
    };
    if ended == "exited" {
        contained.release();
    } else {
        contained.kill(pid).await;
        let _ = tokio::time::timeout(KILL_WAIT, child.wait()).await;
    }
    reporter.log(&format!("the program ended: {ended}"));
    drain(readers, || read.load(Ordering::Relaxed), READER_GRACE).await;
    closed.send_replace(true);
    if ended == "abandoned" {
        return None;
    }
    let delivered = match sent {
        Some(delivered) => delivered,
        None => sender.await,
    };
    delivered.then(|| json!({"end": ended, "exit_code": code}))
}
