//! Turning an agent's registry entry and a run into a process to start: the
//! command, its arguments, working folder, environment and the MCP config.
//! Blocking file work; call it from a blocking thread. The platform-specific
//! parts (finding the executable, the console window, killing a tree) live in
//! `platform`.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::Command;

use crate::platform;

/// An argument that is exactly this is replaced with the run's working copy.
pub const WORKDIR: &str = "{workdir}";

/// Everything one start needs.
pub struct Spec<'a> {
    pub run_id: i64,
    /// `KEY-n`.
    pub issue: &'a str,
    pub project: &'a str,
    /// `assigned`, `mentioned` or `manual`.
    pub reason: &'a str,
    pub message: &'a str,
    pub command: &'a str,
    pub args: &'a [String],
    pub work_dir: Option<&'a str>,
    /// The run's own git worktree and its branch; they replace the working
    /// folder (an explicit `work_dir` never has one).
    pub worktree: Option<(&'a Path, &'a str)>,
    /// The stable folder of the run's agent context: the process starts in it
    /// instead of the working copy (created here), and `AURORA_WORKDIR` still
    /// names the working copy.
    pub context_dir: Option<&'a Path>,
    /// Added after the agent's own arguments (a resume reference).
    pub extra_args: &'a [String],
    /// The MCP config file the tool's adapter asked for, if any.
    pub mcp: Option<McpConfig<'a>>,
    pub data_dir: &'a Path,
    pub base_url: &'a str,
    /// The per-run key's secret.
    pub key: &'a str,
}

/// An MCP config file to write into the run's folder as `mcp.json`. Its
/// content and the arguments that point the program at it are tool knowledge
/// and come from the caller (the server's adapter for the agent's tool).
#[derive(Clone, Copy)]
pub struct McpConfig<'a> {
    pub text: &'a str,
    /// Added after the agent's own arguments; an argument that is exactly
    /// `{mcp_config}` becomes the file's path.
    pub args: &'a [String],
}

pub struct Prepared {
    pub command: Command,
    /// Written to the process's standard input, then it is closed. `None` when
    /// the prompt travels in a `{prompt}` argument.
    pub stdin: Option<String>,
}

/// The folder of one run under the data folder.
pub fn run_dir(data_dir: &Path, run_id: i64) -> PathBuf {
    data_dir.join("runs").join(run_id.to_string())
}

fn substitute(arg: &str, spec: &Spec<'_>, mcp: Option<&Path>, workdir: &Path) -> String {
    // Only as a whole argument, so that text which mentions it is left alone.
    if arg == WORKDIR {
        return workdir.display().to_string();
    }
    let mut out = arg
        .replace("{prompt}", spec.message)
        .replace("{issue}", spec.issue)
        .replace("{run_id}", &spec.run_id.to_string());
    if let Some(path) = mcp {
        out = out.replace("{mcp_config}", &path.display().to_string());
    }
    out
}

/// Whether a variable of this process's environment is handed on to an
/// agent. Every `AURORA_*` variable (in any case) is dropped: the server's own
/// settings and a remote worker's `AURORA_WORKER_KEY` and
/// `AURORA_WORKER_SERVER` never reach an agent, which gets only the run's own
/// `AURORA_*` values set by [`prepare`].
pub fn passes_to_agent(name: &OsStr) -> bool {
    let upper: OsString = name.to_ascii_uppercase();
    !upper.to_string_lossy().starts_with("AURORA_")
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    crate::fsio::write_atomic(path, text.as_bytes())
}

pub fn is_claude(command: &str) -> bool {
    Path::new(command)
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("claude"))
}

/// Builds the command. `Err` is a short reason the run fails with; nothing has
/// been started then.
pub fn prepare(spec: &Spec<'_>) -> Result<Prepared, String> {
    let dir = run_dir(spec.data_dir, spec.run_id);
    std::fs::create_dir_all(&dir)
        .map_err(|err| format!("could not create {}: {err}", dir.display()))?;
    if let Some((tree, _)) = spec.worktree
        && !tree.is_dir()
    {
        return Err(format!(
            "the working copy {} does not exist",
            tree.display()
        ));
    }
    let workdir = spec.worktree.map(|(tree, _)| tree.to_path_buf());
    let cwd = match (spec.context_dir, spec.worktree, spec.work_dir) {
        (Some(folder), _, _) => {
            std::fs::create_dir_all(folder)
                .map_err(|err| format!("could not create {}: {err}", folder.display()))?;
            folder.to_path_buf()
        }
        (None, Some((tree, _)), _) => tree.to_path_buf(),
        (None, None, Some(work)) => {
            let path = PathBuf::from(work);
            if !path.is_dir() {
                return Err(format!("the agent's work_dir {work} does not exist"));
            }
            path
        }
        (None, None, None) => {
            // Not the run folder itself: the MCP config with the key is there.
            let path = dir.join("work");
            std::fs::create_dir_all(&path)
                .map_err(|err| format!("could not create {}: {err}", path.display()))?;
            path
        }
    };

    let resolved = platform::resolve_command(
        spec.command,
        std::env::var_os("PATH"),
        std::env::var("PATHEXT").ok(),
    )?;
    let uses_prompt = spec.args.iter().any(|a| a.contains("{prompt}"));
    let uses_mcp = spec.args.iter().any(|a| a.contains("{mcp_config}"));
    if uses_prompt && resolved.shim {
        return Err(format!(
            "{} is a .cmd/.bat file and the {{prompt}} argument cannot be passed to it safely \
             (cmd.exe quoting cannot carry arbitrary text); send the prompt on standard input \
             instead, or point the agent at the real executable",
            spec.command
        ));
    }
    let mcp_path = match spec.mcp {
        Some(mcp) => {
            let path = dir.join("mcp.json");
            write_private(&path, mcp.text)
                .map_err(|err| format!("could not write {}: {err}", path.display()))?;
            Some(path)
        }
        None if uses_mcp => {
            return Err(
                "the agent's arguments name {mcp_config} but the run has no MCP config".to_string(),
            );
        }
        None => None,
    };

    let mut args: Vec<String> = spec
        .args
        .iter()
        .map(|a| {
            let work = workdir.as_deref().unwrap_or(&cwd);
            substitute(a, spec, mcp_path.as_deref(), work)
        })
        .collect();
    if let (Some(mcp), Some(path)) = (spec.mcp, &mcp_path) {
        args.extend(mcp.args.iter().map(|arg| {
            if arg == "{mcp_config}" {
                path.display().to_string()
            } else {
                arg.clone()
            }
        }));
    }
    args.extend(spec.extra_args.iter().cloned());

    let mut command = Command::new(&resolved.path);
    command.args(&args).current_dir(&cwd);
    command.env_clear();
    for (name, value) in std::env::vars_os() {
        if passes_to_agent(&name) {
            command.env(name, value);
        }
    }
    command
        .env("AURORA_URL", spec.base_url)
        .env("AURORA_API_KEY", spec.key)
        .env("AURORA_ISSUE", spec.issue)
        .env("AURORA_PROJECT", spec.project)
        .env("AURORA_RUN_ID", spec.run_id.to_string())
        .env("AURORA_TRIGGER", spec.reason)
        .env("AURORA_WORKDIR", workdir.as_deref().unwrap_or(&cwd))
        .env("AURORA_MCP_URL", format!("{}/mcp", spec.base_url))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some((_, branch)) = spec.worktree {
        command.env("AURORA_BRANCH", branch);
    }
    platform::prepare(&mut command);
    Ok(Prepared {
        command,
        stdin: (!uses_prompt).then(|| spec.message.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_aurora_variable_of_the_parent_reaches_an_agent() {
        for dropped in [
            "AURORA_WORKER_KEY",
            "aurora_worker_key",
            "Aurora_Worker_Server",
            "AURORA_API_KEY",
            "AURORA_DATA",
        ] {
            assert!(!passes_to_agent(OsStr::new(dropped)), "{dropped}");
        }
        for kept in ["PATH", "USERPROFILE", "MY_AURORA_THING", "AURORA"] {
            assert!(passes_to_agent(OsStr::new(kept)), "{kept}");
        }
    }

    #[test]
    fn the_working_copy_replaces_only_an_argument_that_is_its_placeholder() {
        let spec = Spec {
            run_id: 7,
            issue: "AA-1",
            project: "AA",
            reason: "manual",
            message: "",
            command: "claude",
            args: &[],
            work_dir: None,
            worktree: None,
            context_dir: None,
            extra_args: &[],
            mcp: None,
            data_dir: Path::new("data"),
            base_url: "",
            key: "",
        };
        let work = Path::new("some/copy");
        assert_eq!(
            substitute("{workdir}", &spec, None, work),
            work.display().to_string()
        );
        assert_eq!(
            substitute("see {workdir} {issue}", &spec, None, work),
            "see {workdir} AA-1"
        );
    }
}
