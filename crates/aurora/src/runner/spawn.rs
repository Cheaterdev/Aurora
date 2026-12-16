//! Turning an agent's registry entry and a run into a process to start: the
//! command, its arguments, working folder, environment and the MCP config.
//! Blocking file work; call it from a blocking thread. The platform-specific
//! parts (finding the executable, the console window, killing a tree) live in
//! `platform`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde_json::json;
use tokio::process::Command;

use super::platform;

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
    pub data_dir: &'a Path,
    pub base_url: &'a str,
    /// The per-run key's secret.
    pub key: &'a str,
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
    if arg == crate::claude_args::WORKDIR {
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

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    aurora_store::fsio::write_atomic(path, text.as_bytes())
}

pub(crate) fn is_claude(command: &str) -> bool {
    Path::new(command)
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("claude"))
}

pub(super) fn context_args(
    command: &str,
    args: Vec<String>,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<Vec<String>, String> {
    use aurora_store::project_contexts::{Provider, provider};
    if model.is_none() && effort.is_none() {
        return Ok(args);
    }
    let provider = provider(command)
        .ok_or_else(|| "the agent command no longer supports context overrides".to_string())?;
    let mut result = Vec::with_capacity(args.len() + 4);
    // Put overrides before positional arguments, including a prompt after `--`.
    if let Some(model) = model {
        result.push(format!("--model={model}"));
    }
    if let Some(effort) = effort {
        match provider {
            Provider::Claude => result.push(format!("--effort={effort}")),
            Provider::Codex => result.push(format!("--config=model_reasoning_effort=\"{effort}\"")),
        }
    }
    let mut args = args.into_iter().peekable();
    while let Some(arg) = args.next() {
        if arg == "--" {
            result.push(arg);
            result.extend(args);
            break;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(flag, value)| (flag, Some(value)));
        let value = inline.or_else(|| args.peek().map(String::as_str));
        let overridden = (model.is_some() && matches!(flag, "--model" | "-m"))
            || (effort.is_some() && provider == Provider::Claude && flag == "--effort")
            || (effort.is_some()
                && provider == Provider::Codex
                && matches!(flag, "--config" | "-c")
                && value.is_some_and(|value| {
                    value
                        .split_once('=')
                        .is_some_and(|(key, _)| key.trim() == "model_reasoning_effort")
                }));
        if overridden {
            if inline.is_none() {
                args.next();
            }
        } else {
            result.push(arg);
        }
    }
    Ok(result)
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
    let has_mcp_flag = spec.args.iter().any(|a| a.contains("--mcp-config"));
    let add_mcp_flag = is_claude(spec.command) && !has_mcp_flag && !uses_mcp;
    let mcp_path = if uses_mcp || add_mcp_flag {
        let path = dir.join("mcp.json");
        let config = json!({ "mcpServers": { "aurora": {
            "type": "http",
            "url": format!("{}/mcp", spec.base_url),
            "headers": { "Authorization": format!("Bearer {}", spec.key) },
        } } });
        write_private(&path, &config.to_string())
            .map_err(|err| format!("could not write {}: {err}", path.display()))?;
        Some(path)
    } else {
        None
    };

    let mut args: Vec<String> = spec
        .args
        .iter()
        .map(|a| {
            let work = workdir.as_deref().unwrap_or(&cwd);
            substitute(a, spec, mcp_path.as_deref(), work)
        })
        .collect();
    if let (true, Some(path)) = (add_mcp_flag, &mcp_path) {
        args.push("--mcp-config".to_string());
        args.push(path.display().to_string());
    }
    args.extend(spec.extra_args.iter().cloned());

    let mut command = Command::new(&resolved.path);
    command.args(&args).current_dir(&cwd);
    command.env_clear();
    for (name, value) in std::env::vars_os() {
        let upper: OsString = name.to_ascii_uppercase();
        if !upper.to_string_lossy().starts_with("AURORA_") {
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
