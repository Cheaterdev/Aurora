//! `aurora-worker install | uninstall | status`: start the worker with
//! Windows at the owner's sign-in, as a per-user Scheduled Task.
//!
//! The task ("Aurora worker") runs as the signed-in user, only while that user
//! is signed in, so the worker has the user's profile, tool sign-ins, git
//! credentials and `PATH`. It is registered with the user's own token
//! (`InteractiveToken`): no administrator rights, and no password is asked for
//! or stored. It has no time limit, keeps running on battery, and is restarted
//! after a failure every minute, up to 10 times.
//!
//! The task definition is built here as data ([`task_xml`]) and the calls into
//! the Task Scheduler sit behind [`Scheduler`], so both are tested without
//! touching the real one. The Windows calls are in `windows.rs`; elsewhere
//! (`other.rs`) the commands say they are not supported.
//!
//! **Stopping cleanly.** `uninstall` asks the running worker to stop by
//! writing [`STOP_FILE`] into the worker folder; the worker cancels its runs,
//! reports each as canceled and exits, and `uninstall` waits for that before
//! it ends and removes the task (`--force` does not wait: runs still going
//! become interrupted on the server).
//!
//! **Status.** The running worker keeps [`STATUS_FILE`] in the worker folder
//! (its runs, its tools, when the server last answered); `status` reads it,
//! asks the Task Scheduler about the task and checks that the server answers.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::config;

#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(not(windows), path = "other.rs")]
mod platform;

pub use platform::run_command;

pub mod setup;

pub const TASK_NAME: &str = "Aurora worker";
/// Written by `uninstall` into the worker folder: the running worker cancels
/// its runs and ends.
pub const STOP_FILE: &str = "stop-request";
/// Written by the running worker into its folder for `status`.
pub const STATUS_FILE: &str = "status.json";
/// The pause before a restart after a failure, and how many restarts.
pub const RESTART_INTERVAL: &str = "PT1M";
pub const RESTART_COUNT: u32 = 10;
/// How long `uninstall` waits for the worker to cancel its runs and end.
pub const STOP_WAIT: Duration = Duration::from_secs(120);

/// What the Task Scheduler says about the task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskState {
    Missing,
    Ready,
    Running,
    Disabled,
    /// Another state, as the scheduler named it.
    Other(String),
}

impl TaskState {
    /// The state as Windows names it (`Get-ScheduledTask`'s `State`).
    pub fn parse(text: &str) -> TaskState {
        match text.trim() {
            "" | "Missing" => TaskState::Missing,
            "Ready" => TaskState::Ready,
            "Running" => TaskState::Running,
            "Disabled" => TaskState::Disabled,
            other => TaskState::Other(other.to_string()),
        }
    }

    fn describe(&self) -> String {
        match self {
            TaskState::Missing => "not installed".into(),
            TaskState::Ready => "installed, not running".into(),
            TaskState::Running => "installed, running".into(),
            TaskState::Disabled => "installed, disabled".into(),
            TaskState::Other(state) => format!("installed, {state}"),
        }
    }
}

/// The calls into the Task Scheduler, all for one task by name.
pub trait Scheduler {
    /// Registers the task from its XML definition, replacing one of that name.
    fn create(&self, name: &str, xml: &str) -> Result<(), String>;
    fn start(&self, name: &str) -> Result<(), String>;
    fn state(&self, name: &str) -> Result<TaskState, String>;
    /// Ends the running instance (its process is killed).
    fn end(&self, name: &str) -> Result<(), String>;
    fn delete(&self, name: &str) -> Result<(), String>;
}

/// What the task runs, and as whom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskDefinition {
    /// `DOMAIN\user` of the current user.
    pub user: String,
    pub program: String,
    pub arguments: String,
    pub working_dir: String,
}

impl TaskDefinition {
    /// The worker started through `conhost --headless`, so no console window
    /// opens at sign-in; `config` is passed on when it is not the default.
    pub fn for_worker(
        user: &str,
        conhost: &Path,
        worker: &Path,
        config: Option<&Path>,
        folder: &Path,
    ) -> TaskDefinition {
        let mut arguments = vec![
            "--headless".to_string(),
            quote_windows_arg(&worker.to_string_lossy()),
            "run".to_string(),
        ];
        if let Some(config) = config {
            arguments.push("--config".into());
            arguments.push(quote_windows_arg(&config.to_string_lossy()));
        }
        TaskDefinition {
            user: user.to_string(),
            program: conhost.to_string_lossy().into_owned(),
            arguments: arguments.join(" "),
            working_dir: folder.to_string_lossy().into_owned(),
        }
    }
}

/// One argument as `CommandLineToArgvW` (and Rust's `std::env::args`) read it back.
pub fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\u{b}', '"']) {
        return arg.to_owned();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            c => {
                out.push_str(&"\\".repeat(backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// The task's definition in the Task Scheduler's XML (schema 1.2, Windows 7
/// and later). `schtasks /Create /XML` reads it from a UTF-16 file.
pub fn task_xml(def: &TaskDefinition) -> String {
    let user = xml_escape(&def.user);
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Runs Aurora agents on this PC while {user} is signed in. Installed by aurora-worker install; remove with aurora-worker uninstall.</Description>
    <URI>\{name}</URI>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>true</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
    <RestartOnFailure>
      <Interval>{RESTART_INTERVAL}</Interval>
      <Count>{RESTART_COUNT}</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{program}</Command>
      <Arguments>{arguments}</Arguments>
      <WorkingDirectory>{dir}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#,
        name = xml_escape(TASK_NAME),
        program = xml_escape(&def.program),
        arguments = xml_escape(&def.arguments),
        dir = xml_escape(&def.working_dir),
    )
}

/// Registers the task and starts it. Safe to repeat: the definition is
/// replaced, and a worker already running is left running.
pub fn install(scheduler: &dyn Scheduler, def: &TaskDefinition) -> Result<String, String> {
    let before = scheduler.state(TASK_NAME)?;
    scheduler.create(TASK_NAME, &task_xml(def))?;
    if before == TaskState::Running {
        return Ok(format!(
            "Updated the Scheduled Task \"{TASK_NAME}\". The worker was already running and \
             keeps running; the new definition applies from its next start."
        ));
    }
    scheduler.start(TASK_NAME)?;
    Ok(format!(
        "Installed the Scheduled Task \"{TASK_NAME}\" for {}: it starts the worker when you \
         sign in, and it is starting now. See `aurora-worker status`.",
        def.user
    ))
}

/// Asks the running worker in `folder` to cancel its runs and end.
pub fn request_stop(folder: &Path) -> Result<(), String> {
    let path = folder.join(STOP_FILE);
    aurora_exec::fsio::write_atomic(&path, b"uninstall\n")
        .map_err(|err| format!("could not write {}: {err}", path.display()))
}

/// How `uninstall` waits for the worker.
#[derive(Debug, Clone, Copy)]
pub struct Wait {
    pub limit: Duration,
    pub every: Duration,
}

/// Asks the running worker to stop and waits at most `wait.limit` for it;
/// the state the task is in then.
fn ask_to_stop(scheduler: &dyn Scheduler, folder: &Path, wait: Wait) -> Result<TaskState, String> {
    request_stop(folder)?;
    let deadline = Instant::now() + wait.limit;
    let mut state = TaskState::Running;
    while state == TaskState::Running && Instant::now() < deadline {
        std::thread::sleep(wait.every);
        state = scheduler.state(TASK_NAME)?;
    }
    Ok(state)
}

/// Stops and removes the task. Unless `force`, a running worker is first
/// asked to cancel its runs and end, for at most `wait.limit`. Safe to
/// repeat: a task that is not there is nothing to do.
pub fn uninstall(
    scheduler: &dyn Scheduler,
    folder: &Path,
    force: bool,
    wait: Wait,
) -> Result<String, String> {
    let remove_stop_file = || {
        let _ = std::fs::remove_file(folder.join(STOP_FILE));
    };
    let mut state = scheduler.state(TASK_NAME)?;
    if state == TaskState::Missing {
        remove_stop_file();
        return Ok(format!(
            "The Scheduled Task \"{TASK_NAME}\" is not installed; nothing to remove."
        ));
    }
    let mut said = Vec::new();
    if state == TaskState::Running && !force {
        state = ask_to_stop(scheduler, folder, wait)?;
        if state == TaskState::Running {
            said.push(format!(
                "The worker did not stop within {} seconds; ending it. Runs still going \
                 become interrupted on the server.",
                wait.limit.as_secs()
            ));
        } else {
            said.push("The worker canceled its runs, reported them and stopped.".to_string());
        }
    } else if state == TaskState::Running {
        said.push(
            "Ended the worker without waiting (--force). Runs still going become \
             interrupted on the server."
                .to_string(),
        );
    }
    if state == TaskState::Running {
        scheduler.end(TASK_NAME)?;
    }
    scheduler.delete(TASK_NAME)?;
    remove_stop_file();
    said.push(format!("Removed the Scheduled Task \"{TASK_NAME}\"."));
    Ok(said.join("\n"))
}

/// What `status` found.
#[derive(Debug, Clone)]
pub struct Status {
    pub task: Result<TaskState, String>,
    /// The worker file, or why it could not be read; `Ok(None)`: not paired.
    pub paired: Result<Option<config::Saved>, String>,
    /// Whether the server answered just now; `None` when not asked.
    pub server: Option<Result<(), String>>,
    /// The running worker's status file, if any.
    pub worker: Option<Value>,
    /// Seconds since 1970, to say how old the file's times are.
    pub now: u64,
}

fn ago(now: u64, then: u64) -> String {
    let secs = now.saturating_sub(then);
    match secs {
        0..=119 => format!("{secs} s ago"),
        120..=7199 => format!("{} min ago", secs / 60),
        _ => format!("{} h ago", secs / 3600),
    }
}

/// The text `status` prints.
pub fn render_status(status: &Status) -> String {
    let mut lines = Vec::new();
    lines.push(match &status.task {
        Ok(state) => format!("Scheduled Task \"{TASK_NAME}\": {}", state.describe()),
        Err(err) => format!("Scheduled Task \"{TASK_NAME}\": could not be asked ({err})"),
    });
    match &status.paired {
        Ok(Some(saved)) => {
            lines.push(format!(
                "Worker name: {}",
                saved
                    .name
                    .as_deref()
                    .unwrap_or("not recorded (paired before names were kept)")
            ));
            lines.push(match &status.server {
                Some(Ok(())) => format!("Server {}: answers", saved.server),
                Some(Err(why)) => format!("Server {}: does not answer ({why})", saved.server),
                None => format!("Server {}: not checked", saved.server),
            });
        }
        Ok(None) => lines.push(
            "Not paired: run `aurora-worker pair <server address> <code>` first.".to_string(),
        ),
        Err(err) => lines.push(format!("The worker file could not be read: {err}")),
    }
    let running = matches!(status.task, Ok(TaskState::Running));
    match (&status.worker, running) {
        (Some(file), true) => {
            if let Some(at) = file["last_answer_at"].as_u64() {
                lines.push(format!(
                    "The worker's last poll was answered {}",
                    ago(status.now, at)
                ));
            } else {
                lines.push("The worker has had no answer from the server yet".to_string());
            }
            if let Some(problem) = file["problem"].as_str() {
                lines.push(format!("Last problem: {problem}"));
            }
            let runs: Vec<String> = file["runs"]
                .as_array()
                .map(|ids| {
                    ids.iter()
                        .filter_map(Value::as_i64)
                        .map(|id| id.to_string())
                        .collect()
                })
                .unwrap_or_default();
            lines.push(if runs.is_empty() {
                "Runs: none".to_string()
            } else {
                format!("Runs: {} ({})", runs.len(), runs.join(", "))
            });
            lines.push(match file["tools"].as_array() {
                None => "Tools: not checked yet".to_string(),
                Some(tools) if tools.is_empty() => "Tools: none".to_string(),
                Some(tools) => format!(
                    "Tools: {}",
                    tools
                        .iter()
                        .map(|tool| {
                            let name = tool["name"].as_str().unwrap_or("?");
                            match (tool["status"].as_str(), tool["version"].as_str()) {
                                (Some("ok"), Some(version)) if !version.is_empty() => {
                                    format!("{name} ({version})")
                                }
                                (Some(state), _) => format!("{name} {state}"),
                                (None, _) => name.to_string(),
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("; ")
                ),
            });
        }
        (_, true) => lines.push("The worker has not written its status yet.".to_string()),
        (_, false) => lines.push("Runs and tools: shown while the worker runs.".to_string()),
    }
    lines.join("\n")
}

/// Whether the server at `server` answers its health check.
pub async fn server_answers(server: &crate::address::ServerAddress) -> Result<(), String> {
    match crate::client::get_status(server, "/health", Duration::from_secs(10)).await {
        Ok(200) => Ok(()),
        Ok(status) => Err(format!("HTTP {status} from its health check")),
        Err(crate::client::NoAnswer(why)) => Err(why),
    }
}

/// The running worker's status file in `folder`, if it can be read.
pub fn read_status_file(folder: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(folder.join(STATUS_FILE)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Waits for a stop request in `folder` (polling once a second), takes it
/// away and resolves. A request left from before this worker started is
/// removed first, so it does not stop a later worker.
pub async fn stop_requested(folder: PathBuf) {
    let path = folder.join(STOP_FILE);
    let _ = std::fs::remove_file(&path);
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if path.exists() {
            let _ = std::fs::remove_file(&path);
            return;
        }
    }
}

/// The options `install`, `uninstall` and `status` take.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Args {
    pub config: Option<PathBuf>,
    pub force: bool,
}

/// Parses the arguments after `install`, `uninstall` or `status`.
pub fn parse_args(command: &str, args: &[String]) -> Result<Args, String> {
    let mut parsed = Args::default();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--config" => {
                parsed.config = Some(PathBuf::from(rest.next().ok_or("--config needs a value")?));
            }
            "--force" if command == "uninstall" => parsed.force = true,
            other => return Err(format!("unknown argument {other} for {command}")),
        }
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    /// A Task Scheduler in memory: it records the calls, and `state` answers
    /// from a script, then from what the calls did.
    #[derive(Default)]
    struct Fake {
        calls: RefCell<Vec<String>>,
        xml: RefCell<Option<String>>,
        state: RefCell<Option<TaskState>>,
        script: RefCell<VecDeque<TaskState>>,
    }

    impl Fake {
        fn with(state: TaskState) -> Fake {
            let fake = Fake::default();
            *fake.state.borrow_mut() = Some(state);
            fake
        }
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl Scheduler for Fake {
        fn create(&self, name: &str, xml: &str) -> Result<(), String> {
            self.calls.borrow_mut().push(format!("create {name}"));
            *self.xml.borrow_mut() = Some(xml.to_string());
            let mut state = self.state.borrow_mut();
            if matches!(*state, None | Some(TaskState::Missing)) {
                *state = Some(TaskState::Ready);
            }
            Ok(())
        }
        fn start(&self, name: &str) -> Result<(), String> {
            self.calls.borrow_mut().push(format!("start {name}"));
            *self.state.borrow_mut() = Some(TaskState::Running);
            Ok(())
        }
        fn state(&self, _: &str) -> Result<TaskState, String> {
            if let Some(next) = self.script.borrow_mut().pop_front() {
                *self.state.borrow_mut() = Some(next);
            }
            Ok(self.state.borrow().clone().unwrap_or(TaskState::Missing))
        }
        fn end(&self, name: &str) -> Result<(), String> {
            self.calls.borrow_mut().push(format!("end {name}"));
            *self.state.borrow_mut() = Some(TaskState::Ready);
            Ok(())
        }
        fn delete(&self, name: &str) -> Result<(), String> {
            self.calls.borrow_mut().push(format!("delete {name}"));
            *self.state.borrow_mut() = Some(TaskState::Missing);
            Ok(())
        }
    }

    fn definition() -> TaskDefinition {
        TaskDefinition::for_worker(
            "PC1\\Ann & Bob",
            Path::new("C:\\Windows\\System32\\conhost.exe"),
            Path::new("C:\\Program Files\\Aurora\\aurora-worker.exe"),
            Some(Path::new("D:\\my cfg\\worker.toml")),
            Path::new("C:\\Users\\ann\\AppData\\Local\\Aurora\\worker"),
        )
    }

    const QUICK: Wait = Wait {
        limit: Duration::from_millis(200),
        every: Duration::from_millis(1),
    };

    #[test]
    fn the_task_starts_at_sign_in_as_the_user_without_a_password() {
        let xml = task_xml(&definition());
        for part in [
            "<LogonTrigger>\n      <Enabled>true</Enabled>\n      <UserId>PC1\\Ann &amp; Bob</UserId>",
            "<UserId>PC1\\Ann &amp; Bob</UserId>\n      <LogonType>InteractiveToken</LogonType>",
            "<RunLevel>LeastPrivilege</RunLevel>",
            "<Hidden>true</Hidden>",
            "<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>",
            "<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>",
            "<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>",
            "<RestartOnFailure>\n      <Interval>PT1M</Interval>\n      <Count>10</Count>",
            "<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>",
            "<URI>\\Aurora worker</URI>",
            "<Command>C:\\Windows\\System32\\conhost.exe</Command>",
            "<Arguments>--headless &quot;C:\\Program Files\\Aurora\\aurora-worker.exe&quot; run \
             --config &quot;D:\\my cfg\\worker.toml&quot;</Arguments>",
            "<WorkingDirectory>C:\\Users\\ann\\AppData\\Local\\Aurora\\worker</WorkingDirectory>",
        ] {
            assert!(xml.contains(part), "missing {part:?} in\n{xml}");
        }
        // No password, no stored credential, no elevation.
        for absent in ["Password", "S4U", "HighestAvailable", "<GroupId>"] {
            assert!(!xml.contains(absent), "{absent} in\n{xml}");
        }
        // Without --config the worker uses its default file.
        let plain = TaskDefinition::for_worker(
            "PC1\\ann",
            Path::new("conhost.exe"),
            Path::new("C:\\aurora-worker.exe"),
            None,
            Path::new("C:\\w"),
        );
        assert_eq!(plain.arguments, "--headless C:\\aurora-worker.exe run");
    }

    #[test]
    fn install_registers_and_starts_and_is_safe_to_repeat() {
        let fake = Fake::default();
        let said = install(&fake, &definition()).unwrap();
        assert!(said.contains("starting now"), "{said}");
        assert_eq!(
            fake.calls(),
            ["create Aurora worker", "start Aurora worker"]
        );
        assert_eq!(
            fake.xml.borrow().as_deref(),
            Some(task_xml(&definition()).as_str())
        );

        // Again while it runs: the definition is replaced, the worker left alone.
        let said = install(&fake, &definition()).unwrap();
        assert!(said.contains("already running"), "{said}");
        assert_eq!(
            fake.calls(),
            [
                "create Aurora worker",
                "start Aurora worker",
                "create Aurora worker"
            ]
        );
    }

    #[test]
    fn uninstall_asks_the_worker_to_cancel_its_runs_first() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::with(TaskState::Running);
        fake.script
            .borrow_mut()
            .extend([TaskState::Running, TaskState::Running, TaskState::Ready]);
        let said = uninstall(&fake, dir.path(), false, QUICK).unwrap();
        assert!(said.contains("canceled its runs"), "{said}");
        // It stopped by itself: nothing to end, only to remove.
        assert_eq!(fake.calls(), ["delete Aurora worker"]);
        assert!(!dir.path().join(STOP_FILE).exists());
    }

    #[test]
    fn uninstall_ends_a_worker_that_does_not_stop_in_time() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::with(TaskState::Running);
        let said = uninstall(&fake, dir.path(), false, QUICK).unwrap();
        assert!(said.contains("did not stop within"), "{said}");
        assert_eq!(fake.calls(), ["end Aurora worker", "delete Aurora worker"]);
        assert!(!dir.path().join(STOP_FILE).exists());
    }

    #[test]
    fn uninstall_with_force_does_not_wait_and_a_repeat_is_harmless() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::with(TaskState::Running);
        let wait = Wait {
            limit: Duration::from_secs(3600),
            every: Duration::from_secs(3600),
        };
        let said = uninstall(&fake, dir.path(), true, wait).unwrap();
        assert!(said.contains("--force"), "{said}");
        assert_eq!(fake.calls(), ["end Aurora worker", "delete Aurora worker"]);
        assert!(!dir.path().join(STOP_FILE).exists());

        let said = uninstall(&fake, dir.path(), false, wait).unwrap();
        assert!(said.contains("not installed"), "{said}");
        assert_eq!(fake.calls().len(), 2);
    }

    #[test]
    fn uninstall_of_a_stopped_task_only_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::with(TaskState::Ready);
        uninstall(&fake, dir.path(), false, QUICK).unwrap();
        assert_eq!(fake.calls(), ["delete Aurora worker"]);
        assert!(!dir.path().join(STOP_FILE).exists());
    }

    #[test]
    fn states_are_read_by_their_windows_names() {
        assert_eq!(TaskState::parse("Running\r\n"), TaskState::Running);
        assert_eq!(TaskState::parse("Ready"), TaskState::Ready);
        assert_eq!(TaskState::parse("Disabled"), TaskState::Disabled);
        assert_eq!(TaskState::parse(""), TaskState::Missing);
        assert_eq!(
            TaskState::parse("Queued"),
            TaskState::Other("Queued".into())
        );
    }

    fn saved() -> config::Saved {
        config::Saved {
            server: "https://nas.example:8787".into(),
            key: "aur_secret".into(),
            allow_http: false,
            name: Some("Build PC".into()),
        }
    }

    #[test]
    fn status_shows_the_task_the_server_the_runs_and_the_tools() {
        let file = serde_json::json!({
            "pid": 1, "written_at": 990, "server": "https://nas.example:8787",
            "last_answer_at": 988, "problem": null, "runs": [41, 42],
            "tools": [
                {"name": "claude", "status": "ok", "version": "2.1.3", "path": "c"},
                {"name": "codex", "status": "missing", "version": "", "path": ""}
            ]
        });
        let text = render_status(&Status {
            task: Ok(TaskState::Running),
            paired: Ok(Some(saved())),
            server: Some(Ok(())),
            worker: Some(file),
            now: 1000,
        });
        for line in [
            "Scheduled Task \"Aurora worker\": installed, running",
            "Worker name: Build PC",
            "Server https://nas.example:8787: answers",
            "last poll was answered 12 s ago",
            "Runs: 2 (41, 42)",
            "Tools: claude (2.1.3); codex missing",
        ] {
            assert!(text.contains(line), "missing {line:?} in\n{text}");
        }
        assert!(!text.contains("aur_secret"));
    }

    #[test]
    fn status_without_a_task_or_a_pairing_says_what_to_do() {
        let text = render_status(&Status {
            task: Ok(TaskState::Missing),
            paired: Ok(None),
            server: None,
            worker: None,
            now: 0,
        });
        assert!(text.contains("not installed"), "{text}");
        assert!(text.contains("aurora-worker pair"), "{text}");
        let text = render_status(&Status {
            task: Ok(TaskState::Ready),
            paired: Ok(Some(saved())),
            server: Some(Err("could not connect".into())),
            worker: None,
            now: 0,
        });
        assert!(
            text.contains("does not answer (could not connect)"),
            "{text}"
        );
        assert!(text.contains("shown while the worker runs"), "{text}");
    }

    #[test]
    fn arguments_parse_per_command() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            parse_args("uninstall", &args(&["--force", "--config", "x.toml"])).unwrap(),
            Args {
                config: Some(PathBuf::from("x.toml")),
                force: true
            }
        );
        assert!(parse_args("install", &args(&["--force"])).is_err());
        assert!(parse_args("status", &args(&["--config"])).is_err());
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn the_worker_sees_a_stop_request_but_not_a_stale_one() {
        let dir = tempfile::tempdir().unwrap();
        request_stop(dir.path()).unwrap();
        let mut waiting = Box::pin(stop_requested(dir.path().to_path_buf()));
        // The stale request is gone and does not count.
        let early = tokio::time::timeout(Duration::from_secs(5), &mut waiting).await;
        assert!(early.is_err());
        assert!(!dir.path().join(STOP_FILE).exists());
        request_stop(dir.path()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap();
        assert!(!dir.path().join(STOP_FILE).exists());
    }
}
