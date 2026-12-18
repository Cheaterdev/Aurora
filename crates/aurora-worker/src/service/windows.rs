//! Windows: the Task Scheduler through `schtasks.exe` (register, run, end,
//! delete) and `Get-ScheduledTask` for the state, whose names, unlike
//! `schtasks /Query` text, are the same in every display language.

use std::path::{Path, PathBuf};
use std::process::Command;

use super::{Args, Scheduler, Status, TaskDefinition, TaskState, Wait};
use crate::config;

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

/// `aurora-worker install | uninstall | status` with `args` after the command.
pub fn run_command(command: &str, args: &[String]) -> Result<(), String> {
    let Args { config, force } = super::parse_args(command, args)?;
    let given = config.as_deref().map(absolute).transpose()?;
    let file = match &given {
        Some(file) => file.clone(),
        None => config::default_path()?,
    };
    let folder = match file.parent().filter(|d| !d.as_os_str().is_empty()) {
        Some(dir) => dir.to_path_buf(),
        None => PathBuf::from("."),
    };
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
        "uninstall" => super::uninstall(
            &scheduler,
            &folder,
            force,
            Wait {
                limit: super::STOP_WAIT,
                every: std::time::Duration::from_secs(1),
            },
        )?,
        _ => {
            let paired = config::load_file(&file);
            let server = match &paired {
                Ok(Some(saved)) => Some(
                    match crate::address::ServerAddress::parse(&saved.server, saved.allow_http) {
                        Ok(address) => tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .map_err(|err| format!("could not start: {err}"))?
                            .block_on(super::server_answers(&address)),
                        Err(err) => Err(err),
                    },
                ),
                _ => None,
            };
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or_default();
            super::render_status(&Status {
                task: scheduler.state(super::TASK_NAME),
                paired,
                server,
                worker: super::read_status_file(&folder),
                now,
            })
        }
    };
    println!("{message}");
    Ok(())
}
