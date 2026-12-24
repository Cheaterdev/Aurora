//! Windows: the Task Scheduler through `schtasks.exe` (register, run, end,
//! delete) and `Get-ScheduledTask` for the state, whose names, unlike
//! `schtasks /Query` text, are the same in every display language.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use super::setup::{self, Machine};
use super::{Args, Scheduler, Status, TaskDefinition, TaskState, Wait};
use crate::config;
use crate::pair;

/// How long `setup` waits for the worker it started to report its tools.
const FIRST_REPORT_WAIT: Duration = Duration::from_secs(45);
const STOP: Wait = Wait {
    limit: super::STOP_WAIT,
    every: Duration::from_secs(1),
};

/// The Task Scheduler of this machine, for the current user.
struct SchTasks {
    system: PathBuf,
    /// Where the definition file is written for `schtasks /Create /XML`.
    folder: PathBuf,
}

fn output_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

impl SchTasks {
    fn schtasks(&self, args: &[&str]) -> Result<String, String> {
        let output = Command::new(self.system.join("schtasks.exe"))
            .args(args)
            .output()
            .map_err(|err| format!("could not run schtasks.exe: {err}"))?;
        if output.status.success() {
            Ok(output_text(&output.stdout))
        } else {
            let mut why = output_text(&output.stderr);
            if why.is_empty() {
                why = output_text(&output.stdout);
            }
            Err(format!(
                "schtasks {} failed: {why}",
                args.first().unwrap_or(&"")
            ))
        }
    }
}

impl Scheduler for SchTasks {
    fn create(&self, name: &str, xml: &str) -> Result<(), String> {
        // schtasks reads the definition from a UTF-16 file with its mark.
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(xml.encode_utf16().flat_map(u16::to_le_bytes));
        std::fs::create_dir_all(&self.folder)
            .map_err(|err| format!("could not create {}: {err}", self.folder.display()))?;
        let file = self.folder.join("task-definition.xml");
        aurora_exec::fsio::write_atomic(&file, &bytes)
            .map_err(|err| format!("could not write {}: {err}", file.display()))?;
        let result = self.schtasks(&[
            "/Create",
            "/TN",
            name,
            "/XML",
            &file.to_string_lossy(),
            "/F",
        ]);
        let _ = std::fs::remove_file(&file);
        result.map(|_| ())
    }

    fn start(&self, name: &str) -> Result<(), String> {
        self.schtasks(&["/Run", "/TN", name]).map(|_| ())
    }

    fn state(&self, name: &str) -> Result<TaskState, String> {
        // The name is a constant without quotes; it is put in single quotes.
        let script = format!(
            "$t = Get-ScheduledTask -TaskPath '\\' -TaskName '{name}' -ErrorAction SilentlyContinue; \
             if ($t) {{ [string]$t.State }} else {{ 'Missing' }}"
        );
        let output = Command::new(
            self.system
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe"),
        )
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .map_err(|err| format!("could not run powershell.exe: {err}"))?;
        if !output.status.success() {
            return Err(format!(
                "Get-ScheduledTask failed: {}",
                output_text(&output.stderr)
            ));
        }
        Ok(TaskState::parse(&output_text(&output.stdout)))
    }

    fn end(&self, name: &str) -> Result<(), String> {
        self.schtasks(&["/End", "/TN", name]).map(|_| ())
    }

    fn delete(&self, name: &str) -> Result<(), String> {
        self.schtasks(&["/Delete", "/TN", name, "/F"]).map(|_| ())
    }
}

fn system_dir() -> PathBuf {
    let root = std::env::var_os("SystemRoot")
        .filter(|root| !root.is_empty())
        .unwrap_or_else(|| "C:\\Windows".into());
    PathBuf::from(root).join("System32")
}

/// `DOMAIN\user` of the signed-in user.
fn current_user() -> Result<String, String> {
    let user = std::env::var("USERNAME")
        .ok()
        .filter(|u| !u.is_empty())
        .ok_or("USERNAME is not set; cannot tell who the task should run as")?;
    Ok(
        match std::env::var("USERDOMAIN").ok().filter(|d| !d.is_empty()) {
            Some(domain) => format!("{domain}\\{user}"),
            None => user,
        },
    )
}

fn absolute(path: &Path) -> Result<PathBuf, String> {
    std::path::absolute(path).map_err(|err| format!("{}: {err}", path.display()))
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("could not start: {err}"))
}

fn folder_of(file: &Path) -> PathBuf {
    match file.parent().filter(|d| !d.as_os_str().is_empty()) {
        Some(dir) => dir.to_path_buf(),
        None => PathBuf::from("."),
    }
}

/// What `status` prints.
fn status_text(scheduler: &SchTasks, file: &Path) -> Result<String, String> {
    let paired = config::load_file(file);
    let server = match &paired {
        Ok(Some(saved)) => Some(
            match crate::address::ServerAddress::parse(&saved.server, saved.allow_http) {
                Ok(address) => runtime()?.block_on(super::server_answers(&address)),
                Err(err) => Err(err),
            },
        ),
        _ => None,
    };
    Ok(super::render_status(&Status {
        task: scheduler.state(super::TASK_NAME),
        paired,
        server,
        worker: super::read_status_file(&folder_of(file)),
        now: unix_now(),
    }))
}

/// Waits for a status file written since `since` that lists the tools.
fn wait_for_report(folder: &Path, since: u64) {
    let deadline = std::time::Instant::now() + FIRST_REPORT_WAIT;
    while std::time::Instant::now() < deadline {
        let reported = super::read_status_file(folder).is_some_and(|status| {
            status["tools"].is_array() && status["written_at"].as_u64() >= Some(since)
        });
        if reported {
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn run_setup(args: &[String]) -> Result<(), String> {
    let args = pair::parse_args("setup", args)?;
    let given = args.config.as_deref().map(absolute).transpose()?;
    let file = match &given {
        Some(file) => file.clone(),
        None => config::default_path()?,
    };
    let folder = folder_of(&file);
    let system = system_dir();
    let scheduler = SchTasks {
        system: system.clone(),
        folder: folder.clone(),
    };
    let program =
        std::env::current_exe().map_err(|err| format!("could not find this program: {err}"))?;
    let machine = Machine {
        file: &file,
        config: given.as_deref(),
        program: &program,
        user: &current_user()?,
        conhost: &system.join("conhost.exe"),
    };
    let since = unix_now();
    let outcome = runtime()?.block_on(setup::setup(&scheduler, &args, &machine, STOP))?;
    println!("{}", outcome.said.join("\n"));
    println!("Waiting for the worker to report its tools...");
    wait_for_report(&folder, if outcome.started { since } else { 0 });
    println!("{}", status_text(&scheduler, &file)?);
    Ok(())
}

/// `aurora-worker setup | install | uninstall | status` with `args` after the
/// command.
pub fn run_command(command: &str, args: &[String]) -> Result<(), String> {
    if command == "setup" {
        return run_setup(args);
    }
    let Args { config, force } = super::parse_args(command, args)?;
    let given = config.as_deref().map(absolute).transpose()?;
    let file = match &given {
        Some(file) => file.clone(),
        None => config::default_path()?,
    };
    let folder = folder_of(&file);
    let system = system_dir();
    let scheduler = SchTasks {
        system: system.clone(),
        folder: folder.clone(),
    };
    let message = match command {
        "install" => {
            if config::load_file(&file)?.is_none() {
                return Err(format!(
                    "{} has no pairing: run `aurora-worker pair <server address> <code>` first",
                    file.display()
                ));
            }
            let worker = std::env::current_exe()
                .map_err(|err| format!("could not find this program: {err}"))?;
            let definition = TaskDefinition::for_worker(
                &current_user()?,
                &system.join("conhost.exe"),
                &worker,
                given.as_deref(),
                &folder,
            );
            super::install(&scheduler, &definition)?
        }
        "uninstall" => super::uninstall(&scheduler, &folder, force, STOP)?,
        _ => status_text(&scheduler, &file)?,
    };
    println!("{message}");
    Ok(())
}
