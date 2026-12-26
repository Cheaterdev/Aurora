//! `aurora-worker run`: the poll loop and the runs it holds.
//!
//! **The loop.** Every poll is the heartbeat: it lists the runs this worker
//! holds with their leases, and the answer brings the current settings, the
//! runs to stop (`cancel`: a person asked; `abandon`: the lease is gone) and
//! at most one claimed run with its spec. With a free slot the poll is held
//! by the server (a long poll), so a new run starts within a second;
//! without one it is repeated every few seconds. When the server cannot be
//! reached the loop keeps trying with a growing pause, and the runs go on.
//!
//! **A run** ([`job`]) gets a folder `runs/<id>` under the working folder,
//! its working copy ([`crate::copies`]), and its process, built by the
//! shared execution crate from the spec alone (no shell; every `AURORA_*`
//! variable of this process is dropped and the run's own are set) and held
//! in a job object (Windows) or process group, so it dies with the worker.
//! Its output goes through [`crate::output`] to the server, in order, by
//! offset. The worker enforces the agent's time limit; it stops the process
//! when a person cancels and reports the end, and when the lease is lost it
//! stops the process and reports nothing more: the server already decided.
//! Every report carries a request id and is repeated until it is answered.
//!
//! **Removed threads.** An answer may name folders of threads the server
//! removed; see [`crate::folders`].
//!
//! **After a crash.** A run whose folder still says it is active belonged
//! to a worker that died: its process died with the worker's job object.
//! The new worker never reports it (its lease runs out and the server marks
//! it `interrupted`); it deletes the run's MCP file, which holds the run's
//! key, and leaves the working copy for a person.
//!
//! Nothing here knows a tool: what the agent is (Claude, Codex, a script)
//! only shows in the spec the server sends.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::address::ServerAddress;
use crate::client::{self, NoAnswer};
use crate::config::Config;
use crate::folders::{self, Removals};
use crate::log::Log;
use crate::tools::{self, CustomTool, Found, Probe, Status, Wanted};

pub const POLL_PATH: &str = "/api/v1/worker/poll";
/// Marks a run's folder while the run is this worker's.
pub const ACTIVE_MARK: &str = "active";
/// The run's local copy of its output.
pub const OUTPUT_FILE: &str = "output.log";
/// The file `prepare` writes with the run's key in it.
const MCP_FILE: &str = "mcp.json";

#[derive(Debug, Clone)]
pub struct Options {
    /// The pause between polls when the server is not asked to hold them.
    pub poll_every: Duration,
    /// The longest the server is asked to hold a poll (it allows 25 s).
    pub long_poll: Duration,
    /// The longest pause between tries while the server cannot be reached.
    pub retry_at_most: Duration,
    /// How long output gathers before it is sent.
    pub batch_every: Duration,
    /// The working folder when the server's settings name none.
    pub work_dir: PathBuf,
    /// How often the tools are checked again.
    pub tools_every: Duration,
    /// Where tools are looked for.
    pub probe: Probe,
    /// Where the worker keeps what `aurora-worker status` shows (its runs,
    /// tools and the server's last answer); `None` writes nothing.
    pub status_file: Option<PathBuf>,
}

/// How [`Worker::run_until`] ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    /// Leave: runs still going end with this process and the server marks
    /// them interrupted (Ctrl+C).
    Leave,
    /// Stop every run, report each as canceled, then end (`uninstall`).
    CancelRuns,
}

impl Options {
    pub fn new(work_dir: PathBuf) -> Options {
        Options {
            poll_every: Duration::from_secs(5),
            long_poll: Duration::from_secs(25),
            retry_at_most: Duration::from_secs(10),
            batch_every: Duration::from_millis(250),
            work_dir,
            tools_every: tools::CHECK_EVERY,
            probe: Probe::from_env(),
            status_file: None,
        }
    }
}

/// What a person asked for a run, as the polls said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    No,
    /// Stop it and report the end as canceled.
    Cancel,
    /// Stop it and report nothing more: the lease is gone.
    Abandon,
}

/// The settings this program acts on, out of the server's.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Settings {
    version: i64,
    enabled: bool,
    max_runs: i64,
    lease_secs: u64,
    work_dir: Option<String>,
    tool_paths: BTreeMap<String, String>,
    custom_tools: Vec<CustomTool>,
}

impl Settings {
    fn from_answer(answer: &Value) -> Option<Settings> {
        let outer = answer.get("settings")?;
        let s = outer.get("settings")?;
        Some(Settings {
            version: outer.get("version")?.as_i64()?,
            enabled: s.get("enabled").and_then(Value::as_bool).unwrap_or(true),
            max_runs: s.get("max_runs").and_then(Value::as_i64).unwrap_or(1),
            lease_secs: s.get("lease_secs").and_then(Value::as_u64).unwrap_or(300),
            work_dir: s
                .get("work_dir")
                .and_then(Value::as_str)
                .filter(|dir| !dir.trim().is_empty())
                .map(str::to_string),
            tool_paths: s
                .get("tool_paths")
                .and_then(Value::as_object)
                .map(|paths| {
                    paths
                        .iter()
                        .filter_map(|(name, path)| Some((name.clone(), path.as_str()?.to_string())))
                        .collect()
                })
                .unwrap_or_default(),
            custom_tools: s
                .get("custom_tools")
                .and_then(Value::as_array)
                .map(|tools| {
                    tools
                        .iter()
                        .filter_map(|tool| {
                            Some(CustomTool {
                                name: tool.get("name")?.as_str()?.to_string(),
                                test_command: tool.get("test_command")?.as_str()?.to_string(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    /// What the settings say about tools.
    fn wanted(&self) -> Wanted {
        Wanted {
            paths: self.tool_paths.clone(),
            custom: self.custom_tools.clone(),
        }
    }
}

/// The last finished tool check and the settings it was made for.
struct Checked {
    wanted: Wanted,
    found: Vec<Found>,
    at: Instant,
}

/// What the runs and the loop share.
pub(crate) struct Shared {
    pub(crate) server: ServerAddress,
    key: String,
    pub(crate) log: Log,
    pub(crate) options: Options,
}

/// An answer, or none.
pub(crate) enum Answer {
    Got(u16, Value),
    None(String),
}

impl Shared {
    pub(crate) async fn post(
        &self,
        path: &str,
        body: &Value,
        request_id: &str,
        timeout: Duration,
    ) -> Answer {
        match client::send(
            &self.server,
            path,
            body,
            Some(request_id),
            Some(&self.key),
            timeout,
        )
        .await
        {
            Ok((status, text)) => Answer::Got(
                status,
                serde_json::from_str(text.trim()).unwrap_or(Value::Null),
            ),
            Err(NoAnswer(why)) => Answer::None(why),
        }
    }

    /// The pause before try number `tries` (from 1).
    pub(crate) fn backoff(&self, tries: u32) -> Duration {
        let pause = Duration::from_millis(500).saturating_mul(1 << tries.min(6));
        pause.min(self.options.retry_at_most)
    }
}

/// A random request id with `prefix`.
pub(crate) fn request_id(prefix: &str) -> String {
    let mut bytes = [0_u8; 12];
    if getrandom::fill(&mut bytes).is_err() {
        // Without randomness a repeated id could meet another request's; the
        // time keeps them apart well enough for one machine.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        bytes.copy_from_slice(&nanos.to_le_bytes()[..12]);
    }
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("{prefix}-{hex}")
}

/// A run this worker holds.
struct Held {
    lease_id: String,
    stop: Arc<watch::Sender<Stop>>,
    task: JoinHandle<()>,
}

/// The error text of an answer.
pub(crate) fn error_of(answer: &Value) -> String {
    answer
        .get("error")
        .and_then(Value::as_str)
        .map_or_else(|| answer.to_string(), str::to_string)
        .chars()
        .take(300)
        .collect()
}

/// The worker: polls until `stop` resolves or the server refuses the key.
pub struct Worker {
    shared: Arc<Shared>,
    runs: HashMap<i64, Held>,
    /// The builds of team bases it holds, by build id.
    builds: HashMap<i64, Held>,
    removals: Removals,
    settings: Option<Settings>,
    checked: Option<Checked>,
    checking: Option<(Wanted, JoinHandle<Vec<Found>>)>,
    reported_tools: Option<Value>,
    notice: Option<String>,
    /// When the server last answered a poll, in seconds since 1970.
    last_answer: Option<u64>,
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

impl Worker {
    pub fn new(config: Config, options: Options, log: Log) -> Worker {
        Worker {
            shared: Arc::new(Shared {
                server: config.server,
                key: config.key,
                log,
                options,
            }),
            runs: HashMap::new(),
            builds: HashMap::new(),
            removals: Removals::default(),
            settings: None,
            checked: None,
            checking: None,
            reported_tools: None,
            notice: None,
            last_answer: None,
        }
    }

    /// Writes the status file, if there is one; `problem` is why the last
    /// poll failed. A failed write is not worth stopping for.
    fn write_status(&self, problem: Option<&str>) {
        let Some(path) = &self.shared.options.status_file else {
            return;
        };
        let mut runs: Vec<i64> = self.runs.keys().copied().collect();
        runs.sort_unstable();
        let status = json!({
            "pid": std::process::id(),
            "written_at": unix_now(),
            "server": self.shared.server.to_string(),
            "last_answer_at": self.last_answer,
            "problem": problem,
            "runs": runs,
            "tools": self.checked.as_ref().map(|checked| tools::report(&checked.found)),
        });
        let _ = aurora_exec::fsio::write_atomic(path, status.to_string().as_bytes());
    }

    fn work_dir(&self) -> PathBuf {
        match self.settings.as_ref().and_then(|s| s.work_dir.as_ref()) {
            Some(dir) => PathBuf::from(dir),
            None => self.shared.options.work_dir.clone(),
        }
    }

    /// Runs until `stop` resolves (the runs' processes end with the worker,
    /// and the server interrupts them when their leases run out) or the
    /// server refuses the key (`Err`).
    pub async fn run(self, stop: impl std::future::Future<Output = ()>) -> Result<(), String> {
        self.run_until(async {
            stop.await;
            Ending::Leave
        })
        .await
    }

    /// [`Worker::run`], where `stop` also says how to end. With
    /// [`Ending::CancelRuns`] no new run is claimed; each run held is stopped
    /// and reported canceled (a report the server does not answer is
    /// repeated until it does) before this returns.
    pub async fn run_until(
        mut self,
        stop: impl std::future::Future<Output = Ending>,
    ) -> Result<(), String> {
        let log = self.shared.log.clone();
        log.line(&format!(
            "aurora-worker {} polls {}",
            env!("CARGO_PKG_VERSION"),
            self.shared.server
        ));
        tokio::pin!(stop);
        let (result, end_runs) = tokio::select! {
            result = self.poll_loop() => {
                let end = if result.is_err() { Some(Stop::Abandon) } else { None };
                (result, end)
            }
            ending = &mut stop => match ending {
                Ending::Leave => {
                    log.line("stopping; runs still going end with this process and are interrupted on the server");
                    (Ok(()), None)
                }
                Ending::CancelRuns => {
                    log.line(&format!(
                        "asked to stop: canceling {} run(s) and reporting them, then ending",
                        self.runs.len() + self.builds.len()
                    ));
                    (Ok(()), Some(Stop::Cancel))
                }
            }
        };
        if let Some(end) = end_runs {
            for held in self.runs.values().chain(self.builds.values()) {
                held.stop.send_replace(end);
            }
            for (_, held) in self.runs.drain().chain(self.builds.drain()) {
                let _ = held.task.await;
            }
        }
        self.write_status(Some("the worker stopped"));
        result
    }

    async fn poll_loop(&mut self) -> Result<(), String> {
        let mut failures = 0_u32;
        loop {
            self.runs.retain(|_, held| !held.task.is_finished());
            self.builds.retain(|_, held| !held.task.is_finished());
            self.tend_tools().await;
            let wait = self.wait();
            let tools = self
                .checked
                .as_ref()
                .map(|checked| tools::report(&checked.found));
            let send_tools = tools.is_some() && tools != self.reported_tools;
            let held: Vec<Value> = self
                .runs
                .iter()
                .map(|(id, held)| json!({"run_id": id, "lease_id": held.lease_id}))
                .collect();
            let builds: Vec<Value> = self
                .builds
                .iter()
                .map(|(id, held)| json!({"build_id": id, "lease_id": held.lease_id}))
                .collect();
            let work_dir = self.work_dir();
            self.removals.retry(&work_dir, &self.shared.log);
            let removed: Vec<i64> = self.removals.removed.iter().copied().collect();
            let mut body = json!({"runs": held, "wait_secs": wait.as_secs(),
                                  "starts_at_revision": true,
                                  "builds": builds, "builds_bases": true,
                                  "removes_folders": true,
                                  "removed_contexts": removed,
                                  "kept_contexts": &self.removals.kept});
            if send_tools {
                body["tools"] = tools.clone().unwrap_or(Value::Null);
            }
            let timeout = client::TIMEOUT + wait;
            match self
                .shared
                .post(POLL_PATH, &body, &request_id("poll"), timeout)
                .await
            {
                Answer::Got(200, answer) => {
                    if failures > 0 {
                        self.shared.log.line("the server answers again");
                    }
                    failures = 0;
                    if send_tools {
                        self.reported_tools = tools;
                    }
                    self.last_answer = Some(unix_now());
                    for id in &removed {
                        self.removals.removed.remove(id);
                    }
                    let news = self.take(&answer);
                    self.write_status(None);
                    if !news && wait.is_zero() {
                        tokio::time::sleep(self.shared.options.poll_every).await;
                    }
                }
                Answer::Got(status @ (401 | 403), answer) => {
                    let why = format!(
                        "the server refused the worker key (HTTP {status}: {}); \
                         was the worker revoked? Pair it again",
                        error_of(&answer)
                    );
                    self.shared.log.line(&why);
                    self.write_status(Some(&why));
                    return Err(why);
                }
                Answer::Got(status, answer) => {
                    failures += 1;
                    let why = format!("the poll failed (HTTP {status}): {}", error_of(&answer));
                    self.shared.log.line(&why);
                    self.write_status(Some(&why));
                    tokio::time::sleep(self.shared.backoff(failures)).await;
                }
                Answer::None(why) => {
                    failures += 1;
                    if failures == 1 {
                        self.shared.log.line(&format!(
                            "the server cannot be reached ({why}); runs go on, trying again"
                        ));
                    }
                    self.write_status(Some(&format!("the server cannot be reached: {why}")));
                    tokio::time::sleep(self.shared.backoff(failures)).await;
                }
            }
        }
    }

    /// How long the server may hold the next poll: only with a free slot,
    /// and well inside the lease.
    fn wait(&self) -> Duration {
        let Some(settings) = &self.settings else {
            return Duration::ZERO;
        };
        let held = self.runs.len() + self.builds.len();
        let free = settings.enabled && (held as i64) < settings.max_runs;
        // Until the tools are checked for the current settings the server
        // cannot match runs to this worker; a held poll would only delay
        // the report.
        let current = self
            .checked
            .as_ref()
            .is_some_and(|checked| checked.wanted == settings.wanted());
        if !free || !current {
            return Duration::ZERO;
        }
        let within_lease = Duration::from_secs(settings.lease_secs / 3);
        self.shared.options.long_poll.min(within_lease)
    }

    /// Acts on a poll answer; whether it brought anything.
    fn take(&mut self, answer: &Value) -> bool {
        let first = self.settings.is_none();
        if let Some(settings) = Settings::from_answer(answer) {
            if self.settings.as_ref().map(|s| s.version) != Some(settings.version) {
                self.shared.log.line(&format!(
                    "settings version {}: {}, {} run(s) at once",
                    settings.version,
                    if settings.enabled {
                        "enabled"
                    } else {
                        "paused"
                    },
                    settings.max_runs
                ));
            }
            self.settings = Some(settings);
        }
        if first {
            settle_leftovers(&self.work_dir(), &self.shared.log);
            let left = crate::base::leftovers(&self.work_dir());
            tokio::spawn(crate::base::remove_leftovers(self.shared.log.clone(), left));
            folders::sweep(self.work_dir(), self.shared.log.clone());
        }
        let notice = answer
            .get("notice")
            .and_then(Value::as_str)
            .map(str::to_string);
        if notice != self.notice {
            if let Some(text) = &notice {
                self.shared.log.line(&format!("the server says: {text}"));
            }
            self.notice = notice;
        }
        let mut news = false;
        let gone = ids(answer, "remove_contexts");
        if !gone.is_empty() {
            let work_dir = self.work_dir();
            self.removals.remove(&work_dir, &gone, &self.shared.log);
            news = !self.removals.removed.is_empty();
            folders::sweep(work_dir, self.shared.log.clone());
        }
        for (list, stop) in [("abandon", Stop::Abandon), ("cancel", Stop::Cancel)] {
            for id in ids(answer, list) {
                if let Some(held) = self.runs.get(&id) {
                    news = true;
                    let before = held.stop.send_replace(stop);
                    if before != stop {
                        self.shared.log.line(&format!(
                            "run {id}: {}",
                            match stop {
                                Stop::Abandon => "the lease is lost; stopping it",
                                _ => "a person canceled it; stopping it",
                            }
                        ));
                    }
                }
            }
        }
        for (list, stop) in [
            ("abandon_builds", Stop::Abandon),
            ("cancel_builds", Stop::Cancel),
        ] {
            for id in ids(answer, list) {
                if let Some(held) = self.builds.get(&id) {
                    news = true;
                    if held.stop.send_replace(stop) != stop {
                        self.shared
                            .log
                            .line(&format!("build {id}: the server ended it; stopping it"));
                    }
                }
            }
        }
        let offer = &answer["offer"];
        if offer.is_object() {
            news = true;
            self.start(offer);
        }
        let build = &answer["build"];
        if build.is_object() {
            news = true;
            self.start_build(build);
        }
        news
    }

    fn start_build(&mut self, offer: &Value) {
        let (Some(build_id), Some(lease_id), false) = (
            offer["build_id"].as_i64(),
            offer["lease_id"].as_str().map(str::to_string),
            // A replayed answer: the server ends the build with its lease.
            offer.get("message").is_none(),
        ) else {
            self.shared
                .log
                .line("the server offered a build without its spec; ignored");
            return;
        };
        let work_dir = self.work_dir();
        let tool_path = offer["tool"].as_str().and_then(|tool| self.tool_path(tool));
        let (stop, watch) = watch::channel(Stop::No);
        let stop = Arc::new(stop);
        let task = tokio::spawn(crate::base::run(
            self.shared.clone(),
            work_dir,
            tool_path,
            offer.clone(),
            stop.clone(),
            watch,
        ));
        self.builds.insert(
            build_id,
            Held {
                lease_id,
                stop,
                task,
            },
        );
    }

    fn start(&mut self, offer: &Value) {
        let (Some(run_id), Some(lease_id)) = (
            offer["run_id"].as_i64(),
            offer["lease_id"].as_str().map(str::to_string),
        ) else {
            self.shared
                .log
                .line("the server offered a run without its id or lease; ignored");
            return;
        };
        if offer.get("key").and_then(Value::as_str).is_none() {
            // A replayed answer: the spec was shown once, to a poll whose
            // answer was lost. The lease runs out on the server.
            self.shared.log.line(&format!(
                "run {run_id} was claimed by a poll whose answer was lost; the server will interrupt it"
            ));
            return;
        }
        let work_dir = self.work_dir();
        let tool_path = offer["tool"].as_str().and_then(|tool| self.tool_path(tool));
        let (stop, watch) = watch::channel(Stop::No);
        let stop = Arc::new(stop);
        let task = tokio::spawn(crate::job::run(
            self.shared.clone(),
            work_dir,
            tool_path,
            offer.clone(),
            stop.clone(),
            watch,
        ));
        self.runs.insert(
            run_id,
            Held {
                lease_id,
                stop,
                task,
            },
        );
    }
}

impl Worker {
    /// Takes a finished tool check, and starts one when the settings are
    /// known and there is none for them yet or the last is old.
    async fn tend_tools(&mut self) {
        if self
            .checking
            .as_ref()
            .is_some_and(|(_, task)| task.is_finished())
            && let Some((wanted, task)) = self.checking.take()
        {
            match task.await {
                Ok(found) => {
                    let before = self.checked.as_ref().map(|c| &c.found);
                    if before != Some(&found) {
                        self.shared.log.line(&describe(&found));
                    }
                    self.checked = Some(Checked {
                        wanted,
                        found,
                        at: Instant::now(),
                    });
                }
                Err(err) => self
                    .shared
                    .log
                    .line(&format!("the tool check failed: {err}")),
            }
        }
        let Some(wanted) = self.settings.as_ref().map(Settings::wanted) else {
            return;
        };
        if self
            .checking
            .as_ref()
            .is_some_and(|(asked, _)| *asked == wanted)
        {
            return;
        }
        let due = match &self.checked {
            None => true,
            Some(checked) => {
                checked.wanted != wanted || checked.at.elapsed() >= self.shared.options.tools_every
            }
        };
        if !due {
            return;
        }
        if let Some((_, old)) = self.checking.take() {
            old.abort();
        }
        let probe = self.shared.options.probe.clone();
        let asked = wanted.clone();
        let task = tokio::spawn(async move { tools::detect(&probe, &asked).await });
        self.checking = Some((wanted, task));
    }

    /// The program for a run's tool: the owner's, else the one the last
    /// check found working. `None`: the spec's own command.
    fn tool_path(&self, tool: &str) -> Option<String> {
        if let Some(path) = self
            .settings
            .as_ref()
            .and_then(|s| s.tool_paths.get(tool))
            .filter(|path| !path.trim().is_empty())
        {
            return Some(path.clone());
        }
        self.checked.as_ref().and_then(|checked| {
            checked
                .found
                .iter()
                .find(|found| found.name == tool && found.status == Status::Ok)
                .map(|found| found.path.clone())
        })
    }
}

/// One log line about the tools.
fn describe(found: &[Found]) -> String {
    let parts: Vec<String> = found
        .iter()
        .map(|tool| match tool.status {
            Status::Ok => format!("{} {} ({})", tool.name, tool.version, tool.path),
            other => format!(
                "{} {}: {}",
                tool.name,
                other.as_str(),
                tool.problem.as_deref().unwrap_or("")
            ),
        })
        .collect();
    format!("tools: {}", parts.join("; "))
}

fn ids(answer: &Value, list: &str) -> Vec<i64> {
    answer
        .get(list)
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default()
}

/// The runs a previous worker process left: their processes died with it.
/// Nothing is reported (the server interrupts them when their leases run
/// out, and their output is never sent twice); the file with each run's key
/// is deleted and the working copy is left for a person.
pub fn settle_leftovers(work_dir: &Path, log: &Log) {
    let Ok(entries) = std::fs::read_dir(work_dir.join("runs")) else {
        return;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.join(ACTIVE_MARK).exists() {
            continue;
        }
        let _ = std::fs::remove_file(dir.join(MCP_FILE));
        let _ = std::fs::remove_file(dir.join(ACTIVE_MARK));
        log.line(&format!(
            "run {} was going when the worker stopped; its process ended with it and the \
             server marks it interrupted; its working copy, if any, is kept",
            entry.file_name().to_string_lossy()
        ));
    }
}

/// Ends a run's local state: the file with its key goes, the mark too.
pub(crate) fn close_folder(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(MCP_FILE));
    let _ = std::fs::remove_file(dir.join(ACTIVE_MARK));
}

/// A lock that a panic elsewhere does not poison for good.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_come_from_the_answer() {
        let answer = json!({"settings": {"version": 3, "settings": {
            "enabled": false, "max_runs": 2, "lease_secs": 60, "work_dir": "D:\\w",
            "tool_paths": {"stub": "C:\\stub.exe"},
            "custom_tools": [{"name": "mine", "test_command": "mine -v"}]}}});
        let s = Settings::from_answer(&answer).unwrap();
        assert_eq!(
            (s.version, s.enabled, s.max_runs, s.lease_secs),
            (3, false, 2, 60)
        );
        assert_eq!(s.work_dir.as_deref(), Some("D:\\w"));
        assert_eq!(s.wanted().paths["stub"], "C:\\stub.exe");
        assert_eq!(
            s.wanted().custom,
            [CustomTool {
                name: "mine".into(),
                test_command: "mine -v".into()
            }]
        );
    }

    #[test]
    fn leftovers_lose_their_key_file_and_keep_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path().join("runs").join("7");
        std::fs::create_dir_all(&run).unwrap();
        for name in [ACTIVE_MARK, MCP_FILE, OUTPUT_FILE] {
            std::fs::write(run.join(name), "x").unwrap();
        }
        let done = dir.path().join("runs").join("6");
        std::fs::create_dir_all(&done).unwrap();
        std::fs::write(done.join(MCP_FILE), "x").unwrap();
        settle_leftovers(dir.path(), &Log::stderr());
        assert!(!run.join(ACTIVE_MARK).exists());
        assert!(!run.join(MCP_FILE).exists());
        assert!(run.join(OUTPUT_FILE).exists());
        // A folder that was not active is not touched.
        assert!(done.join(MCP_FILE).exists());
    }

    #[test]
    fn request_ids_are_fit_for_the_header() {
        let id = request_id("poll");
        assert!(id.len() >= 8 && id.len() <= 128);
        assert!(
            id.chars()
                .all(|c| c.is_ascii_alphanumeric() || "._:-".contains(c))
        );
        assert_ne!(id, request_id("poll"));
    }
}
