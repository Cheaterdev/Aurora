//! Which tools this machine has: at start and every few minutes the worker
//! runs `<tool> --version` for each known tool ([`KNOWN_TOOLS`]) and the
//! owner's test command for each custom tool, and reports name, version,
//! path and whether it worked with every poll.
//!
//! A tool is looked for on `PATH` (with `PATHEXT` on Windows) and in the
//! usual install folders ([`crate::platform::install_dirs`]), unless the
//! owner gave its program on the Workers page. Each check runs with no
//! window, no standard input, none of this process's `AURORA_*` variables
//! (the worker key among them) and a time limit; a check that runs over is
//! killed with everything it started.
//!
//! **What detection never does.** It starts nothing but the version check
//! (or the owner's test command), so it never starts an agent, and it never
//! opens a file: finding a program only asks whether a file of that name
//! exists. So no tool's sign-in files are read, and whether a tool is signed
//! in is reported as `unknown`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use aurora_exec::platform;
use serde_json::{Value, json};

/// The tools every worker looks for.
pub const KNOWN_TOOLS: [&str; 3] = ["claude", "codex", "git"];
/// How long one check may take.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the checks are repeated.
pub const CHECK_EVERY: Duration = Duration::from_secs(5 * 60);
/// The longest version and path the server keeps.
const MAX_VERSION_CHARS: usize = 100;
const MAX_PATH_CHARS: usize = 1024;

/// A tool the owner added: the name runs refer to and the command that
/// checks it (for example `mytool --version`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomTool {
    pub name: String,
    pub test_command: String,
}

/// What the owner's settings say about tools.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Wanted {
    /// Tool name to the program to use instead of looking for it.
    pub paths: BTreeMap<String, String>,
    pub custom: Vec<CustomTool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    Missing,
    Broken,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Missing => "missing",
            Status::Broken => "broken",
        }
    }
}

/// What one check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub name: String,
    /// The first line the check printed; empty unless it worked.
    pub version: String,
    /// The program that was run; empty when none was found.
    pub path: String,
    pub status: Status,
    /// Why it is missing or broken, for the worker's log.
    pub problem: Option<String>,
}

impl Found {
    /// The form the server's poll takes. Whether the tool is signed in is
    /// never looked at (see the module notes).
    pub fn to_json(&self) -> Value {
        json!({"name": self.name, "version": self.version, "path": self.path,
               "status": self.status.as_str(), "signed_in": "unknown"})
    }
}

/// The list in the form the server's poll takes.
pub fn report(found: &[Found]) -> Value {
    Value::Array(found.iter().map(Found::to_json).collect())
}

/// Where and how tools are looked for.
#[derive(Debug, Clone)]
pub struct Probe {
    /// `PATH`.
    pub path_var: Option<OsString>,
    /// `PATHEXT` (Windows only).
    pub pathext: Option<String>,
    /// Searched after `PATH`.
    pub dirs: Vec<PathBuf>,
    pub timeout: Duration,
}

impl Probe {
    /// This process's `PATH` and the usual install folders.
    pub fn from_env() -> Probe {
        Probe {
            path_var: std::env::var_os("PATH"),
            pathext: std::env::var("PATHEXT").ok(),
            dirs: crate::platform::install_dirs(&|name| std::env::var_os(name)),
            timeout: CHECK_TIMEOUT,
        }
    }

    /// `PATH` followed by the install folders.
    fn search_path(&self) -> OsString {
        let mut dirs: Vec<PathBuf> = self
            .path_var
            .as_ref()
            .map(|p| std::env::split_paths(p).collect())
            .unwrap_or_default();
        dirs.extend(self.dirs.iter().cloned());
        // A folder whose name holds the separator cannot be listed; skip it.
        dirs.retain(|dir| std::env::join_paths([dir]).is_ok());
        std::env::join_paths(dirs).unwrap_or_default()
    }
}

/// One check to make: the tool's name, the program to look for and the
/// arguments of the check.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Check {
    name: String,
    program: String,
    args: Vec<String>,
}

/// The checks the settings ask for: each known tool with `--version`, each
/// custom tool with its test command (a custom tool of a known name replaces
/// it), and the owner's program for a tool wherever one is given.
fn checks(wanted: &Wanted) -> Vec<Check> {
    let mut checks: BTreeMap<String, Check> = KNOWN_TOOLS
        .iter()
        .map(|name| {
            (
                name.to_string(),
                Check {
                    name: name.to_string(),
                    program: name.to_string(),
                    args: vec!["--version".into()],
                },
            )
        })
        .collect();
    for tool in &wanted.custom {
        let mut words = words(&tool.test_command).into_iter();
        let program = words.next().unwrap_or_else(|| tool.name.clone());
        checks.insert(
            tool.name.clone(),
            Check {
                name: tool.name.clone(),
                program,
                args: words.collect(),
            },
        );
    }
    for (name, path) in &wanted.paths {
        let path = path.trim();
        if path.is_empty() {
            continue;
        }
        let check = checks.entry(name.clone()).or_insert_with(|| Check {
            name: name.clone(),
            program: String::new(),
            args: vec!["--version".into()],
        });
        check.program = path.to_string();
    }
    checks.into_values().collect()
}

/// A command line split into words: spaces separate them, double quotes
/// group them. No shell is involved.
fn words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut any = false;
    for c in line.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    words.push(std::mem::take(&mut word));
                    any = false;
                }
            }
            c => {
                word.push(c);
                any = true;
            }
        }
    }
    if any {
        words.push(word);
    }
    words
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Checks every tool the settings ask for, at the same time; sorted by name.
pub async fn detect(probe: &Probe, wanted: &Wanted) -> Vec<Found> {
    let search = probe.search_path();
    let mut set = tokio::task::JoinSet::new();
    for check in checks(wanted) {
        let search = search.clone();
        let pathext = probe.pathext.clone();
        let timeout = probe.timeout;
        set.spawn(async move { run_check(check, search, pathext, timeout).await });
    }
    let mut found = Vec::new();
    while let Some(done) = set.join_next().await {
        if let Ok(one) = done {
            found.push(one);
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

async fn run_check(
    check: Check,
    search: OsString,
    pathext: Option<String>,
    timeout: Duration,
) -> Found {
    let missing = |problem: String| Found {
        name: check.name.clone(),
        version: String::new(),
        path: String::new(),
        status: Status::Missing,
        problem: Some(problem),
    };
    if check.program.is_empty() {
        return missing("no program given".into());
    }
    let resolved = match platform::resolve_command(&check.program, Some(search), pathext) {
        Ok(resolved) => resolved,
        Err(why) => return missing(why),
    };
    let path = clip(&resolved.path.to_string_lossy(), MAX_PATH_CHARS);
    let broken = |problem: String| Found {
        name: check.name.clone(),
        version: String::new(),
        path: path.clone(),
        status: Status::Broken,
        problem: Some(problem),
    };
    let mut command = tokio::process::Command::new(&resolved.path);
    command
        .args(&check.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (name, _) in std::env::vars_os() {
        if !aurora_exec::spawn::passes_to_agent(&name) {
            command.env_remove(&name);
        }
    }
    platform::prepare(&mut command);
    let (child, contained) = match platform::spawn(&mut command) {
        Ok(started) => started,
        Err(err) => return broken(format!("could not start it: {err}")),
    };
    let pid = child.id().unwrap_or(0);
    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => {
            contained.release();
            output
        }
        Ok(Err(err)) => {
            contained.kill(pid).await;
            return broken(format!("could not read its answer: {err}"));
        }
        Err(_) => {
            contained.kill(pid).await;
            return broken(format!(
                "no answer within {} seconds",
                timeout.as_secs().max(1)
            ));
        }
    };
    if !output.status.success() {
        return broken(match output.status.code() {
            Some(code) => format!("the check exited with code {code}"),
            None => "the check was killed".into(),
        });
    }
    let first_line = |bytes: &[u8]| {
        String::from_utf8_lossy(bytes)
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(str::to_string)
    };
    let version = first_line(&output.stdout)
        .or_else(|| first_line(&output.stderr))
        .unwrap_or_default();
    Found {
        name: check.name,
        version: clip(&version, MAX_VERSION_CHARS),
        path,
        status: Status::Ok,
        problem: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_split_on_spaces_and_keep_quoted_ones_together() {
        assert_eq!(words("mytool --version"), ["mytool", "--version"]);
        assert_eq!(
            words(r#""C:\Program Files\x\x.exe"  -v "" end"#),
            [r"C:\Program Files\x\x.exe", "-v", "", "end"]
        );
        assert!(words("   ").is_empty());
    }

    #[test]
    fn checks_cover_known_custom_and_overridden_tools() {
        let wanted = Wanted {
            paths: BTreeMap::from([
                ("codex".into(), r"D:\bin\codex.cmd".into()),
                ("mine".into(), r"D:\mine.exe".into()),
                ("git".into(), "  ".into()),
                ("solo".into(), r"D:\solo.exe".into()),
            ]),
            custom: vec![CustomTool {
                name: "mine".into(),
                test_command: "mine status --short".into(),
            }],
        };
        let checks = checks(&wanted);
        let by = |name: &str| checks.iter().find(|c| c.name == name).unwrap().clone();
        assert_eq!(checks.len(), 5);
        assert_eq!(by("claude").program, "claude");
        assert_eq!(by("claude").args, ["--version"]);
        assert_eq!(by("codex").program, r"D:\bin\codex.cmd");
        // A blank override is no override.
        assert_eq!(by("git").program, "git");
        // The owner's program with the custom tool's own test arguments.
        assert_eq!(by("mine").program, r"D:\mine.exe");
        assert_eq!(by("mine").args, ["status", "--short"]);
        // A program for a tool that is neither known nor custom: checked with --version.
        assert_eq!(by("solo").args, ["--version"]);
    }

    #[test]
    fn the_report_never_claims_a_sign_in() {
        let found = Found {
            name: "claude".into(),
            version: "2.0.1".into(),
            path: "c".into(),
            status: Status::Ok,
            problem: None,
        };
        assert_eq!(
            report(&[found]),
            json!([{"name": "claude", "version": "2.0.1", "path": "c",
                    "status": "ok", "signed_in": "unknown"}])
        );
    }

    #[cfg(windows)]
    #[test]
    fn install_dirs_are_the_usual_windows_folders() {
        let root = tempfile::tempdir().unwrap();
        let local = root.path().join("local");
        std::fs::create_dir_all(local.join("Programs").join("Git")).unwrap();
        let env = |name: &str| -> Option<OsString> {
            match name {
                "APPDATA" => Some(root.path().join("roaming").into()),
                "USERPROFILE" => Some(root.path().join("me").into()),
                "LOCALAPPDATA" => Some(local.clone().into()),
                _ => None,
            }
        };
        let dirs = crate::platform::install_dirs(&env);
        let git = local.join("Programs").join("Git");
        assert_eq!(
            dirs,
            [
                root.path().join("roaming").join("npm"),
                root.path().join("me").join(".local").join("bin"),
                local.join("Programs"),
                git.join("bin"),
                git.join("cmd"),
                git.clone(),
            ]
        );
    }
}
