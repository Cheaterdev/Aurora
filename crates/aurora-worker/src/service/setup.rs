//! `aurora-worker setup <address> <code>`: everything a new machine needs in
//! one command. It keeps a copy of the program in the worker folder, pairs,
//! installs the sign-in task and starts it.
//!
//! Every step looks at what is already there, so a repeat changes nothing and
//! a newer program only replaces the older one: a machine already paired with
//! the same server keeps its key, and the code is then not used.

use std::path::{Path, PathBuf};

use serde_json::json;

use super::{Scheduler, TASK_NAME, TaskDefinition, TaskState, Wait};
use crate::address::ServerAddress;
use crate::client;
use crate::config;
use crate::pair::{self, PairArgs};

/// A report on a run that cannot exist: it changes nothing, and the server
/// refuses a revoked key before it looks for the run.
const PROBE_PATH: &str = "/api/v1/worker/runs/0/finish";

/// The program's name in the worker folder.
pub fn program_name() -> String {
    format!("aurora-worker{}", std::env::consts::EXE_SUFFIX)
}

/// What `setup` works with on this machine.
#[derive(Debug)]
pub struct Machine<'a> {
    /// The worker file, as an absolute path; the program is kept beside it.
    pub file: &'a Path,
    /// The worker file, when it is not the default one.
    pub config: Option<&'a Path>,
    /// The program that is running now.
    pub program: &'a Path,
    /// `DOMAIN\user` the task runs as.
    pub user: &'a str,
    pub conhost: &'a Path,
}

#[derive(Debug)]
pub struct Outcome {
    /// What was done, one line each.
    pub said: Vec<String>,
    /// Where the program is kept.
    pub program: PathBuf,
    /// The worker was started by this call, so its status file is not yet new.
    pub started: bool,
}

async fn key_refused(server: &ServerAddress, key: &str) -> bool {
    let answer = client::send(
        server,
        PROBE_PATH,
        &json!({}),
        None,
        Some(key),
        client::TIMEOUT,
    )
    .await;
    matches!(answer, Ok((401, _)))
}

/// Puts `bytes` at `dest`, all or nothing. A program that is still running
/// cannot be written over on Windows but can be renamed, so it is moved aside.
fn replace_program(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    let failed = |err: std::io::Error| format!("could not write {}: {err}", dest.display());
    let Err(first) = aurora_exec::fsio::write_atomic_with(dest, bytes, executable) else {
        return Ok(());
    };
    if !dest.is_file() {
        return Err(failed(first));
    }
    let aside = dest.with_extension("old.exe");
    let _ = std::fs::remove_file(&aside);
    std::fs::rename(dest, &aside).map_err(|_| failed(first))?;
    aurora_exec::fsio::write_atomic_with(dest, bytes, executable).map_err(|err| {
        let _ = std::fs::rename(&aside, dest);
        failed(err)
    })
}

/// A new file has no right to run on Unix until it is given one; on Windows
/// there is nothing to set.
fn executable(path: &Path) -> std::io::Result<()> {
    let permissions = std::env::current_exe()
        .and_then(std::fs::metadata)?
        .permissions();
    std::fs::set_permissions(path, permissions)
}

/// Sets the machine up, or brings it up to date.
pub async fn setup(
    scheduler: &dyn Scheduler,
    args: &PairArgs,
    machine: &Machine<'_>,
    wait: Wait,
) -> Result<Outcome, String> {
    let folder = match machine.file.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => return Err("the worker file needs a folder".into()),
    };
    std::fs::create_dir_all(folder)
        .map_err(|err| format!("could not create {}: {err}", folder.display()))?;
    let dest = folder.join(program_name());
    let bytes = std::fs::read(machine.program)
        .map_err(|err| format!("could not read {}: {err}", machine.program.display()))?;
    let changed = std::fs::read(&dest).ok().as_deref() != Some(bytes.as_slice());

    let server = ServerAddress::parse(&args.address, args.options.allow_http)?;
    let paired = match config::load_file(machine.file)? {
        Some(saved) if saved.server == server.to_string() => {
            !key_refused(&server, &saved.key).await
        }
        _ => false,
    };
    let mut said = Vec::new();
    if paired {
        said.push(format!(
            "Already paired with {server}; the code was not used."
        ));
    } else {
        let new = pair::pair(&args.address, &args.code, &args.options, machine.file).await?;
        said.push(format!(
            "Paired with {} as worker {:?}.",
            new.server, new.worker_name
        ));
    }

    // A running worker would go on with the old program or the old key.
    let mut state = scheduler.state(TASK_NAME)?;
    if state == TaskState::Running && (changed || !paired) {
        state = super::ask_to_stop(scheduler, folder, wait)?;
        if state == TaskState::Running {
            scheduler.end(TASK_NAME)?;
            said.push("Ended the running worker; it did not stop in time.".into());
        } else {
            said.push("Stopped the running worker to restart it.".into());
        }
        let _ = std::fs::remove_file(folder.join(super::STOP_FILE));
        state = TaskState::Ready;
    }
    if changed {
        replace_program(&dest, &bytes)?;
        said.push(format!("Copied the program to {}.", dest.display()));
    }
    let definition =
        TaskDefinition::for_worker(machine.user, machine.conhost, &dest, machine.config, folder);
    said.push(super::install(scheduler, &definition)?);
    Ok(Outcome {
        said,
        program: dest,
        started: state != TaskState::Running,
    })
}
