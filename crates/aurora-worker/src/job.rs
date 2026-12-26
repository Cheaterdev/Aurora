//! One claimed run, from its working copy to its finish report; see
//! [`crate::run`] for the rules.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aurora_exec::capture::drain;
use aurora_exec::git::Git;
use aurora_exec::platform;
use aurora_exec::spawn::{self, McpConfig, Spec};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::copies::{self, CopySpec, Made};
use crate::output::{Feed, Spool, Stream};
use crate::run::{
    ACTIVE_MARK, Answer, OUTPUT_FILE, Shared, Stop, close_folder, error_of, lock, request_id,
};

/// The most text one output request carries.
const BATCH_BYTES: usize = 256 * 1024;
/// How long a clone or fetch may take.
pub(crate) const SYNC_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How long the pipes may stay open after the process tree ended.
pub(crate) const READER_GRACE: Duration = Duration::from_secs(3);
/// How long a stopped process may take to be gone.
pub(crate) const KILL_WAIT: Duration = Duration::from_secs(10);
const REPORT_TIMEOUT: Duration = Duration::from_secs(30);

/// How the process ended, as `finish` says it.
enum Ended {
    Exited(Option<i32>),
    TimedOut,
    Canceled,
    Abandoned,
}

/// What the run's spec gives, read once.
struct RunSpec {
    run_id: i64,
    lease_id: String,
    key: String,
    issue: String,
    project: String,
    reason: String,
    command: String,
    args: Vec<String>,
    extra_args: Vec<String>,
    /// The MCP config's text and the arguments that name it, as the server's
    /// adapter for the tool decided; the worker knows no tool.
    mcp: Option<(String, Vec<String>)>,
    work_dir: Option<String>,
    message: String,
    context_id: Option<i64>,
    /// `None` from an older server: the context names the build folder.
    build_key: Option<i64>,
    /// Which of that folder's slots; 0 from an older server.
    build_slot: i64,
    /// How the program is told which session to start from.
    session: Session,
    server_url: String,
    limit: Option<Duration>,
}

/// What the server says beside `extra_args` and the message, in an offer and
/// again when a session is to be started over.
#[derive(Default)]
struct Session {
    /// The base's folder a forked thread runs in.
    thread_folder: Option<String>,
    /// The commit the forked or resumed session knows the code at.
    changes_since: Option<String>,
    /// What the program prints when it cannot continue the session.
    gone: Option<String>,
}

impl Session {
    fn read(value: &Value) -> Session {
        let text = |name: &str| value[name].as_str().map(str::to_string);
        Session {
            // It names a folder of this machine, so only a base's number.
            thread_folder: text("thread_folder").filter(|name| {
                !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit() || b == b'-')
            }),
            changes_since: text("changes_since"),
            gone: text("gone").filter(|gone| !gone.is_empty()),
        }
    }
}

/// Adds to the message what changed in the code since the session last knew it,
/// and returns that text for the server.
async fn tell_changes(spec: &mut RunSpec, code: Option<&Path>) -> Option<String> {
    let commit = spec.session.changes_since.take()?;
    let changes = Git::system().changes_since(code?, &commit).await;
    spec.message = format!("{}\n\n{changes}", spec.message.trim_end());
    Some(changes)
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

impl RunSpec {
    fn read(offer: &Value) -> Result<RunSpec, String> {
        let text = |name: &str| {
            offer[name]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("the run's spec has no {name}"))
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
        Ok(RunSpec {
            run_id: offer["run_id"]
                .as_i64()
                .ok_or("the run's spec has no run_id")?,
            lease_id: text("lease_id")?,
            key: text("key")?,
            issue: text("issue")?,
            project: text("project")?,
            reason: text("reason")?,
            command: text("command")?,
            args: strings(&offer["args"]),
            extra_args: strings(&offer["extra_args"]),
            mcp: offer["mcp"]["text"]
                .as_str()
                .map(|text| (text.to_string(), strings(&offer["mcp"]["args"]))),
            work_dir: offer["work_dir"].as_str().map(str::to_string),
            message: text("message")?,
            context_id: offer["context_id"].as_i64(),
            build_key: offer["build_key"].as_i64(),
            build_slot: offer["build_slot"].as_i64().unwrap_or(0).max(0),
            session: Session::read(offer),
            server_url: text("server_url")?,
            limit,
        })
    }
}

/// Reports on one run or one build of a base, each with its own request id,
/// repeated until answered.
pub(crate) struct Reporter {
    pub(crate) shared: Arc<Shared>,
    /// `run` or `build`.
    pub(crate) kind: &'static str,
    pub(crate) id: i64,
    pub(crate) lease_id: String,
    pub(crate) stop: Arc<watch::Sender<Stop>>,
}

pub(crate) enum Reported {
    /// The server answered with this status and body.
    Answered(u16, Value),
    /// The lease is gone (stop said so, or the server did).
    Lost,
}

impl Reporter {
    pub(crate) fn log(&self, text: &str) {
        self.shared
            .log
            .line(&format!("{} {}: {text}", self.kind, self.id));
    }

    fn path(&self, route: &str) -> String {
        format!("/api/v1/worker/{}s/{}/{route}", self.kind, self.id)
    }

    fn abandoned(&self) -> bool {
        *self.stop.borrow() == Stop::Abandon
    }

    /// The lease is gone: nothing more is reported, the process is stopped.
    fn lose(&self, why: &str) {
        if self.stop.send_replace(Stop::Abandon) != Stop::Abandon {
            self.log(&format!(
                "{why}; stopping the run and reporting nothing more"
            ));
        }
    }

    /// Sends `body` (with the lease) to the run's `route` until the server
    /// answers, with one request id for every try.
    async fn report(&self, route: &str, mut body: Value) -> Reported {
        body["lease_id"] = json!(self.lease_id);
        let path = self.path(route);
        let id = request_id(route);
        let mut tries = 0_u32;
        loop {
            if self.abandoned() {
                return Reported::Lost;
            }
            match self.shared.post(&path, &body, &id, REPORT_TIMEOUT).await {
                Answer::Got(status, answer) if status < 500 => {
                    return Reported::Answered(status, answer);
                }
                Answer::Got(status, answer) => {
                    tries += 1;
                    if tries == 1 {
                        self.log(&format!(
                            "{route} failed (HTTP {status}): {}; trying again",
                            error_of(&answer)
                        ));
                    }
                }
                Answer::None(why) => {
                    tries += 1;
                    if tries == 1 {
                        self.log(&format!("{route} got no answer ({why}); trying again"));
                    }
                }
            }
            tokio::time::sleep(self.shared.backoff(tries)).await;
        }
    }

    /// `started`; `false` when the run is not this worker's any more.
    async fn started(&self, body: Value) -> bool {
        match self.report("started", body).await {
            Reported::Answered(200, _) => true,
            Reported::Answered(status, answer) => {
                self.lose(&format!(
                    "the server refused started (HTTP {status}: {})",
                    error_of(&answer)
                ));
                false
            }
            Reported::Lost => false,
        }
    }

    /// Asks how to start the program again without the session it could not
    /// continue; `None` when the server does not say.
    async fn start_over(&self, pid: u32) -> Option<Value> {
        match self
            .report("started", json!({"pid": pid, "fresh": true}))
            .await
        {
            Reported::Answered(200, mut answer) => {
                Some(answer["restart"].take()).filter(Value::is_object)
            }
            Reported::Answered(status, answer) => {
                self.log(&format!(
                    "the server refused a new start (HTTP {status}): {}",
                    error_of(&answer)
                ));
                None
            }
            Reported::Lost => None,
        }
    }

    pub(crate) async fn finish(&self, body: Value) {
        match self.report("finish", body).await {
            Reported::Answered(200, answer) => {
                let run = &answer["run"];
                if run.is_null() {
                    self.log("reported its end");
                } else {
                    self.log(&format!(
                        "finished: {} {}",
                        run["status"].as_str().unwrap_or("?"),
                        run["error"].as_str().unwrap_or("")
                    ));
                }
            }
            Reported::Answered(status, answer) => self.log(&format!(
                "the server refused finish (HTTP {status}): {}",
                error_of(&answer)
            )),
            Reported::Lost => {}
        }
    }
}

/// Runs one claimed run. `stop` is the loop's handle on it, `watch` what it
/// says; the run sets it to `Abandon` itself when the server says the lease
/// is gone.
pub(crate) async fn run(
    shared: Arc<Shared>,
    work_dir: PathBuf,
    tool_path: Option<String>,
    offer: Value,
    stop: Arc<watch::Sender<Stop>>,
    watch: watch::Receiver<Stop>,
) {
    let run_id = offer["run_id"].as_i64().unwrap_or_default();
    let reporter = Reporter {
        shared: shared.clone(),
        kind: "run",
        id: run_id,
        lease_id: offer["lease_id"].as_str().unwrap_or_default().to_string(),
        stop,
    };
    let folder = spawn::run_dir(&work_dir, run_id);
    let spec = match RunSpec::read(&offer) {
        Ok(spec) => spec,
        Err(why) => {
            reporter.log(&why);
            reporter
                .finish(json!({"end": "not_started", "error": why}))
                .await;
            return;
        }
    };
    if let Err(err) = std::fs::create_dir_all(&folder)
        .and_then(|()| std::fs::write(folder.join(ACTIVE_MARK), spec.lease_id.as_bytes()))
    {
        let why = format!("could not make the run's folder: {err}");
        reporter.log(&why);
        reporter
            .finish(json!({"end": "not_started", "error": why}))
            .await;
        return;
    }
    reporter.log(&format!("claimed ({})", spec.issue));
    drive(
        &reporter, &work_dir, &folder, tool_path, &offer, spec, watch,
    )
    .await;
    close_folder(&folder);
}

async fn drive(
    reporter: &Reporter,
    work_dir: &Path,
    folder: &Path,
    tool_path: Option<String>,
    offer: &Value,
    mut spec: RunSpec,
    mut watch: watch::Receiver<Stop>,
) {
    let made = match CopySpec::from_spec(offer) {
        None => None,
        Some(copy) => {
            let sync = Git::system().with_timeout(SYNC_TIMEOUT);
            match copies::make(&Git::system(), &sync, work_dir, &copy).await {
                Ok(made) => Some(made),
                Err(why) => {
                    reporter.log(&why);
                    reporter
                        .finish(json!({"end": "working_copy_failed", "error": why,
                                       "worktree": copies::failed_report(&why)}))
                        .await;
                    return;
                }
            }
        }
    };
    let early = *watch.borrow();
    if early != Stop::No {
        if early == Stop::Cancel {
            let mut body = json!({"end": "canceled"});
            if let Some(report) = end_of_copy(made.as_ref()).await {
                body["worktree"] = report;
            }
            reporter.finish(body).await;
        }
        return;
    }

    let code = made
        .as_ref()
        .map(|made| made.path.clone())
        .or_else(|| spec.work_dir.as_ref().map(PathBuf::from));
    let changes = tell_changes(&mut spec, code.as_deref()).await;
    // For a session forked after a new start, told with `finish`.
    let mut later_changes = None;
    let spawned = start(&spec, work_dir, tool_path.clone(), made.as_ref()).await;
    let (mut child, mut contained, mut stdin) = match spawned {
        Ok(spawned) => spawned,
        Err(why) => {
            reporter.log(&format!("could not start: {why}"));
            let mut body = json!({"end": "not_started", "error": why});
            if let Some(report) = end_of_copy(made.as_ref()).await {
                body["worktree"] = report;
            }
            reporter.finish(body).await;
            return;
        }
    };
    let mut pid = child.id().unwrap_or(0);
    reporter.log(&format!("started, pid {pid}"));

    let spool = match Spool::create(&folder.join(OUTPUT_FILE)) {
        Ok(spool) => Arc::new(Mutex::new(spool)),
        Err(err) => {
            contained.kill(pid).await;
            let _ = child.wait().await;
            let why = format!("could not write the output file: {err}");
            reporter.log(&why);
            reporter
                .finish(json!({"end": "not_started", "error": why}))
                .await;
            return;
        }
    };
    // Bytes read from the pipes, to tell a reader still at work from one
    // waiting on a pipe held open.
    let read = Arc::new(AtomicU64::new(0));
    let (closed, closed_watch) = watch::channel(false);
    let mut started = json!({"pid": pid});
    if let Some(made) = made.as_ref() {
        started["worktree"] = copies::started_report(made);
    }
    if let Some(changes) = changes {
        started["changes"] = json!(changes);
    }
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
    // A lost session forks the base again, and a failed fork starts fresh.
    let mut restarts = 0_u8;
    let ended = loop {
        let from = lock(&spool).written();
        if let (Some(mut pipe), Some(text)) = (child.stdin.take(), stdin.take()) {
            tokio::spawn(async move {
                let _ = pipe.write_all(text.as_bytes()).await;
                let _ = pipe.shutdown().await;
            });
        }
        let mut readers = Vec::new();
        if let Some(out) = child.stdout.take() {
            readers.push(tokio::spawn(pump(
                out,
                Feed::new(Stream::Out, &spec.key),
                spool.clone(),
                read.clone(),
            )));
        }
        if let Some(err) = child.stderr.take() {
            readers.push(tokio::spawn(pump(
                err,
                Feed::new(Stream::Err, &spec.key),
                spool.clone(),
                read.clone(),
            )));
        }
        let ended = loop {
            let stop_now = *watch.borrow_and_update();
            match stop_now {
                Stop::Cancel => break Ended::Canceled,
                Stop::Abandon => break Ended::Abandoned,
                Stop::No => {}
            }
            tokio::select! {
                status = child.wait() => break Ended::Exited(status.ok().and_then(|s| s.code())),
                () = sleep_until(deadline) => break Ended::TimedOut,
                changed = watch.changed() => if changed.is_err() { break Ended::Abandoned },
                done = &mut sender, if sent.is_none() => sent = Some(done),
            }
        };
        match ended {
            Ended::Exited(_) => contained.release(),
            _ => {
                contained.kill(pid).await;
                let _ = tokio::time::timeout(KILL_WAIT, child.wait()).await;
            }
        }
        reporter.log(match &ended {
            Ended::Exited(_) => "the process ended",
            Ended::TimedOut => "the time limit passed; stopped",
            Ended::Canceled => "stopped: a person canceled it",
            Ended::Abandoned => "stopped: the lease is lost",
        });
        drain(readers, || read.load(Ordering::Relaxed), READER_GRACE).await;

        let gone = matches!(&ended, Ended::Exited(code) if *code != Some(0))
            && restarts < 2
            && spec
                .session
                .gone
                .as_deref()
                .is_some_and(|gone| lock(&spool).says_since(from, gone));
        if !gone {
            break ended;
        }
        // The server hears the new start only after what led to it.
        while sent.is_none() {
            let delivered = {
                let spool = lock(&spool);
                spool.sent() >= spool.written()
            };
            if delivered {
                break;
            }
            tokio::select! {
                done = &mut sender => sent = Some(done),
                () = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }
        let Some(next) = reporter.start_over(pid).await else {
            break ended;
        };
        restarts += 1;
        if let Some(message) = next["message"].as_str() {
            spec.message = message.to_string();
        }
        spec.extra_args = strings(&next["extra_args"]);
        spec.session = Session::read(&next);
        later_changes = tell_changes(&mut spec, code.as_deref()).await;
        match start(&spec, work_dir, tool_path.clone(), made.as_ref()).await {
            Ok(next) => (child, contained, stdin) = next,
            Err(why) => {
                reporter.log(&format!("could not start again: {why}"));
                break ended;
            }
        }
        pid = child.id().unwrap_or(pid);
        reporter.log(&format!("started again, pid {pid}"));
    };
    closed.send_replace(true);
    if matches!(ended, Ended::Abandoned) {
        return;
    }
    let delivered = match sent {
        Some(delivered) => delivered,
        None => sender.await,
    };
    if !delivered {
        return;
    }
    let mut body = match ended {
        Ended::Exited(code) => json!({"end": "exited", "exit_code": code}),
        Ended::TimedOut => json!({"end": "timed_out"}),
        _ => json!({"end": "canceled"}),
    };
    if let Some(report) = end_of_copy(made.as_ref()).await {
        body["worktree"] = report;
    }
    if let Some(changes) = later_changes {
        body["changes"] = json!(changes);
    }
    reporter.finish(body).await;
}

/// The `worktree` of `finish`: the copy is looked at and removed when clean.
async fn end_of_copy(made: Option<&Made>) -> Option<Value> {
    match made {
        Some(made) => Some(copies::end_report(&Git::system(), made).await),
        None => None,
    }
}

pub(crate) async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

type Started = (tokio::process::Child, platform::Contained, Option<String>);

/// Builds the process from the spec with the shared execution crate and
/// starts it contained.
async fn start(
    spec: &RunSpec,
    work_dir: &Path,
    tool_path: Option<String>,
    made: Option<&Made>,
) -> Result<Started, String> {
    let command = tool_path.unwrap_or_else(|| spec.command.clone());
    let context_dir = match &spec.session.thread_folder {
        Some(name) => Some(work_dir.join("base-folders").join(name)),
        None => spec
            .context_id
            .map(|id| work_dir.join("contexts").join(id.to_string())),
    };
    let build_vars = aurora_exec::build::vars_from_env();
    let build_dir = spec
        .build_key
        .or(spec.context_id)
        .map(|id| aurora_exec::build::slot_folder(work_dir, id, &spec.project, spec.build_slot));
    let prepared = spawn::prepare(&Spec {
        run_id: spec.run_id,
        issue: &spec.issue,
        project: &spec.project,
        reason: &spec.reason,
        message: &spec.message,
        command: &command,
        args: &spec.args,
        work_dir: spec.work_dir.as_deref(),
        worktree: made.map(|made| (made.path.as_path(), made.branch.as_str())),
        context_dir: context_dir.as_deref(),
        build: build_dir
            .as_deref()
            .map(|folder| (folder, build_vars.as_slice())),
        extra_args: &spec.extra_args,
        mcp: spec.mcp.as_ref().map(|(text, args)| McpConfig {
            text,
            args: args.as_slice(),
        }),
        data_dir: work_dir,
        base_url: &spec.server_url,
        key: &spec.key,
    })?;
    let mut command = prepared.command;
    let (child, contained) = platform::spawn(&mut command)
        .map_err(|err| format!("could not start {}: {err}", spec.command))?;
    Ok((child, contained, prepared.stdin))
}

/// Reads one pipe to its end into the spool.
pub(crate) async fn pump<R: AsyncRead + Unpin>(
    mut reader: R,
    mut feed: Feed,
    spool: Arc<Mutex<Spool>>,
    read: Arc<AtomicU64>,
) {
    let mut chunk = vec![0_u8; 8192];
    loop {
        let text = match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                read.fetch_add(n as u64, Ordering::Relaxed);
                feed.push(&chunk[..n])
            }
        };
        let _ = lock(&spool).append(feed.stream, &text);
    }
    let text = feed.finish();
    let _ = lock(&spool).append(feed.stream, &text);
}

/// Says `started`, then sends the output in order until the process ended
/// and everything is delivered (`true`), or the lease is lost (`false`).
pub(crate) async fn send_output(
    reporter: &Reporter,
    started: Value,
    spool: Arc<Mutex<Spool>>,
    mut closed: watch::Receiver<bool>,
    mut stop: watch::Receiver<Stop>,
) -> bool {
    if !reporter.started(started).await {
        return false;
    }
    let path = reporter.path("output");
    let every = reporter.shared.options.batch_every;
    // A batch keeps its request id until the server answers it.
    let mut pending: Option<(crate::output::Batch, String)> = None;
    let mut tries = 0_u32;
    loop {
        if reporter.abandoned() {
            return false;
        }
        let is_closed = *closed.borrow_and_update();
        if pending.is_none() {
            let next = lock(&spool).next_batch(BATCH_BYTES);
            match next {
                Ok(Some(batch)) => pending = Some((batch, request_id("output"))),
                Ok(None) if is_closed => return true,
                Ok(None) => {
                    tokio::select! {
                        () = tokio::time::sleep(every) => {}
                        _ = closed.changed() => {}
                        _ = stop.changed() => {}
                    }
                    continue;
                }
                Err(err) => {
                    reporter.log(&format!("could not read the output file: {err}"));
                    return true;
                }
            }
        }
        let Some((batch, id)) = &pending else {
            continue;
        };
        let body = json!({"lease_id": reporter.lease_id, "offset": batch.offset,
                          "stream": batch.stream.code(), "data": batch.text});
        match reporter.shared.post(&path, &body, id, REPORT_TIMEOUT).await {
            Answer::Got(200, answer) => {
                tries = 0;
                let end = answer["offset"]
                    .as_u64()
                    .unwrap_or(batch.offset + batch.text.len() as u64);
                let caught_up = {
                    let mut spool = lock(&spool);
                    spool.acknowledge(end);
                    spool.sent() >= spool.written()
                };
                pending = None;
                if caught_up && !is_closed {
                    tokio::time::sleep(every).await;
                }
            }
            Answer::Got(409, answer) if answer["expected_offset"].is_u64() => {
                let from = answer["expected_offset"].as_u64().unwrap_or_default();
                reporter.log(&format!(
                    "the server asks for the output from offset {from}"
                ));
                lock(&spool).resend_from(from);
                pending = None;
            }
            Answer::Got(status, answer) if status < 500 => {
                reporter.lose(&format!(
                    "the server refused output (HTTP {status}: {})",
                    error_of(&answer)
                ));
                return false;
            }
            Answer::Got(..) | Answer::None(_) => {
                tries += 1;
                tokio::select! {
                    () = tokio::time::sleep(reporter.shared.backoff(tries)) => {}
                    _ = stop.changed() => {}
                }
            }
        }
    }
}
