//! The Claude Code settings of the agent form: reading an agent's arguments into
//! them and building the arguments from them. Nothing here is stored; an agent
//! is still just a command and its arguments.
//!
//! The flags are those of the program's `--help`. `--allowedTools` and
//! `--add-dir` take any number of values, so everything built here is a flag
//! followed by its own values, and each such list is ended by the next flag
//! (the runner's `--mcp-config` and `--resume` included) or by the end.

use serde::{Deserialize, Serialize};

/// The permission rule for every tool of the MCP server the runner configures.
const AURORA_TOOLS: &str = "mcp__aurora";

/// What an agent needs to commit its work, and nothing that sends it anywhere.
const COMMIT_PATTERNS: [&str; 2] = ["git add *", "git commit *"];

/// Replaced by the runner with the run's working copy.
pub const WORKDIR: &str = aurora_exec::spawn::WORKDIR;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub edit_files: bool,
    pub aurora_tools: bool,
    pub strict_mcp: bool,
    /// Allow [`COMMIT_PATTERNS`].
    pub commit: bool,
    pub run_commands: bool,
    /// Command patterns, without the surrounding `Bash(...)`.
    pub patterns: Vec<String>,
    pub folders: Vec<String>,
    /// Pass the working copy as an extra folder too.
    pub add_workdir: bool,
    pub pass_model: bool,
    /// Everything else, kept in order.
    pub extra: Vec<String>,
}

impl Settings {
    /// What a new agent starts with.
    pub fn for_new_agent() -> Self {
        Self {
            edit_files: true,
            aurora_tools: true,
            strict_mcp: true,
            commit: true,
            pass_model: true,
            ..Self::default()
        }
    }
}

fn is_flag(arg: &str) -> bool {
    arg.len() > 1 && arg.starts_with('-')
}

/// A value the form's one-per-line boxes give back unchanged.
fn is_line(text: &str) -> bool {
    !text.is_empty() && text.trim() == text && !text.contains(['\n', '\r'])
}

fn is_pattern(text: &str) -> bool {
    is_line(text) && !text.contains(['(', ')'])
}

fn pattern_of(rule: &str) -> Option<&str> {
    rule.strip_prefix("Bash(")?
        .strip_suffix(')')
        .filter(|inner| is_pattern(inner))
}

/// Reads arguments into the settings. A flag and the values after it are taken
/// together, and only when the whole group means exactly what a setting means;
/// otherwise the whole group stays in `extra`, so removing a recognised group
/// never changes what a neighbouring flag receives.
pub fn parse(args: &[String], model: Option<&str>) -> Settings {
    let model = model.filter(|m| !m.is_empty());
    let mut found = Settings {
        pass_model: model.is_none(),
        ..Settings::default()
    };
    // After `--` nothing is a flag any more.
    if args.iter().any(|a| a == "--") {
        found.extra = args.to_vec();
        return found;
    }
    let count = |name: &str| {
        args.iter()
            .filter(|a| *a == name || a.starts_with(&format!("{name}=")))
            .count()
    };
    let one_mode = count("--permission-mode") == 1;
    let one_model = count("--model") == 1;

    let mut start = 0;
    while start < args.len() {
        let mut end = start + 1;
        while end < args.len() && !is_flag(&args[end]) {
            end += 1;
        }
        let group = &args[start..end];
        start = end;
        let values = &group[1..];
        let single = match values {
            [value] => Some(value.as_str()),
            _ => None,
        };
        let taken = match group[0].as_str() {
            "-p" | "--print" | "--verbose" => values.is_empty(),
            "--output-format" => single == Some("stream-json"),
            "--permission-mode" if one_mode && single == Some("acceptEdits") => {
                found.edit_files = true;
                true
            }
            "--strict-mcp-config" if values.is_empty() => {
                found.strict_mcp = true;
                true
            }
            "--allowedTools" | "--allowed-tools"
                if !values.is_empty()
                    && values
                        .iter()
                        .all(|v| v == AURORA_TOOLS || pattern_of(v).is_some()) =>
            {
                for value in values {
                    match pattern_of(value) {
                        Some(pattern) => {
                            found.run_commands = true;
                            found.patterns.push(pattern.to_string());
                        }
                        None => found.aurora_tools = true,
                    }
                }
                true
            }
            "--add-dir" if !values.is_empty() && values.iter().all(|v| is_line(v)) => {
                for value in values {
                    if value == WORKDIR {
                        found.add_workdir = true;
                    } else {
                        found.folders.push(value.clone());
                    }
                }
                true
            }
            "--model" if one_model && model.is_some() && single == model => {
                found.pass_model = true;
                true
            }
            _ => false,
        };
        if !taken {
            found.extra.extend_from_slice(group);
        }
    }
    // Both or neither: one of the two alone stays an ordinary pattern.
    if COMMIT_PATTERNS
        .iter()
        .all(|c| found.patterns.iter().any(|p| p == c))
    {
        found.commit = true;
        found
            .patterns
            .retain(|p| !COMMIT_PATTERNS.contains(&p.as_str()));
        found.run_commands = !found.patterns.is_empty();
    }
    found
}

/// The arguments of an agent with these settings. `Err` says what to correct.
pub fn build(settings: &Settings, model: Option<&str>) -> Result<Vec<String>, String> {
    let mut ours: Vec<String> = Vec::new();
    let mut push = |items: &[&str]| ours.extend(items.iter().map(|s| s.to_string()));

    push(&["-p", "--output-format", "stream-json", "--verbose"]);
    if settings.edit_files {
        push(&["--permission-mode", "acceptEdits"]);
    }
    if settings.strict_mcp {
        push(&["--strict-mcp-config"]);
    }

    let mut allowed = Vec::new();
    if settings.aurora_tools {
        allowed.push(AURORA_TOOLS.to_string());
    }
    if settings.commit {
        allowed.extend(COMMIT_PATTERNS.map(|p| format!("Bash({p})")));
    }
    if settings.run_commands {
        if settings.patterns.is_empty() {
            return Err("\"Run commands\" is on: list at least one command pattern.".into());
        }
        for pattern in &settings.patterns {
            if !is_pattern(pattern) {
                return Err(format!(
                    "The command pattern \"{pattern}\" cannot be used: write one per line, \
                     without brackets or spaces around it."
                ));
            }
            if settings.commit && COMMIT_PATTERNS.contains(&pattern.as_str()) {
                continue;
            }
            allowed.push(format!("Bash({pattern})"));
        }
    }
    if !allowed.is_empty() {
        push(&["--allowedTools"]);
        ours.extend(allowed);
    }

    let mut folders = Vec::new();
    for folder in &settings.folders {
        if !is_line(folder) || is_flag(folder) {
            return Err(format!("\"{folder}\" is not a folder."));
        }
        folders.push(folder.clone());
    }
    if settings.add_workdir {
        folders.push(WORKDIR.to_string());
    }
    if !folders.is_empty() {
        ours.push("--add-dir".to_string());
        ours.extend(folders);
    }

    if let Some(model) = model.map(str::trim).filter(|m| !m.is_empty())
        && settings.pass_model
    {
        ours.push("--model".to_string());
        ours.push(model.to_string());
    }

    // The extra arguments go first: a flag of theirs that takes many values is
    // then ended by `-p`, and a repeated single flag is decided by ours. Behind
    // a `--` nothing would be read as a flag, so then ours go first.
    let mut args = settings.extra.clone();
    if args.iter().any(|a| a == "--") {
        ours.extend(args);
        return Ok(ours);
    }
    args.extend(ours);
    Ok(args)
}

fn quoted(arg: &str) -> String {
    let plain = !arg.is_empty()
        && !arg
            .chars()
            .any(|c| c.is_whitespace() || "\"'()*?&|<>;$`".contains(c));
    if plain {
        arg.to_string()
    } else {
        format!("\"{}\"", arg.replace('"', "\\\""))
    }
}

/// The command as a person would read it, with what the runner adds. Only for
/// showing: no shell is involved in starting a run.
pub fn command_line(command: &str, args: &[String]) -> String {
    let mut parts = vec![quoted(command)];
    parts.extend(args.iter().map(|a| quoted(a)));
    let has_mcp = args
        .iter()
        .any(|a| a.contains("--mcp-config") || a.contains("{mcp_config}"));
    if !has_mcp {
        parts.push("--mcp-config <the run's file>".to_string());
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    const ALWAYS: [&str; 4] = ["-p", "--output-format", "stream-json", "--verbose"];

    #[test]
    fn the_fixed_flags_are_always_there() {
        assert_eq!(
            build(&Settings::default(), Some("opus")).unwrap(),
            strings(&ALWAYS)
        );
    }

    #[test]
    fn every_setting_becomes_its_flag_and_lists_are_ended_by_a_flag_or_the_end() {
        let settings = Settings {
            run_commands: true,
            patterns: strings(&["cargo test *", "git status"]),
            folders: strings(&["D:/shared docs"]),
            add_workdir: true,
            extra: strings(&["--effort", "high"]),
            ..Settings::for_new_agent()
        };
        assert_eq!(
            build(&settings, Some("opus")).unwrap(),
            strings(&[
                "--effort",
                "high",
                "-p",
                "--output-format",
                "stream-json",
                "--verbose",
                "--permission-mode",
                "acceptEdits",
                "--strict-mcp-config",
                "--allowedTools",
                "mcp__aurora",
                "Bash(git add *)",
                "Bash(git commit *)",
                "Bash(cargo test *)",
                "Bash(git status)",
                "--add-dir",
                "D:/shared docs",
                "{workdir}",
                "--model",
                "opus",
            ])
        );
        let built = build(&settings, Some("opus")).unwrap();
        assert_eq!(parse(&built, Some("opus")), settings);
    }

    #[test]
    fn a_new_agent_may_add_and_commit_and_nothing_more_in_git() {
        let built = build(&Settings::for_new_agent(), None).unwrap();
        let git: Vec<_> = built.iter().filter(|a| a.contains("git")).collect();
        assert_eq!(git, ["Bash(git add *)", "Bash(git commit *)"]);
        assert_eq!(parse(&built, None), Settings::for_new_agent());

        // One of the two alone is an ordinary pattern.
        let one = strings(&["--allowedTools", "Bash(git commit *)"]);
        let found = parse(&one, None);
        assert!(!found.commit && found.run_commands);
        assert_eq!(found.patterns, strings(&["git commit *"]));

        // Listed by hand as well, they are not passed twice.
        let both = Settings {
            run_commands: true,
            patterns: strings(&["git add *"]),
            ..Settings::for_new_agent()
        };
        let again = build(&both, None).unwrap();
        assert_eq!(again, built);
    }

    #[test]
    fn command_patterns_count_only_when_commands_are_on() {
        let off = Settings {
            patterns: strings(&["rm *"]),
            ..Settings::default()
        };
        assert_eq!(build(&off, None).unwrap(), strings(&ALWAYS));
        let empty = Settings {
            run_commands: true,
            ..Settings::default()
        };
        assert!(build(&empty, None).is_err());
        let bracket = Settings {
            run_commands: true,
            patterns: strings(&["a) Edit(b"]),
            ..Settings::default()
        };
        assert!(build(&bracket, None).is_err());
        let flag = Settings {
            folders: strings(&["--dangerously-skip-permissions"]),
            ..Settings::default()
        };
        assert!(build(&flag, None).is_err());
    }

    #[test]
    fn what_is_not_exact_stays_in_the_extra_arguments() {
        for args in [
            &["--dangerously-skip-permissions"][..],
            &["--permission-mode", "plan"],
            &[
                "--permission-mode",
                "plan",
                "--permission-mode",
                "acceptEdits",
            ],
            &["--permission-mode=acceptEdits"],
            &["--allowedTools", "mcp__aurora", "Edit"],
            &["--allowedTools", "Bash(a),Bash(b)"],
            &["--allowedTools", "Bash"],
            &["--model", "sonnet"],
            &["--output-format", "json"],
            &["-p", "{prompt}"],
            &["--strict-mcp-config", "word"],
            &["--add-dir", " padded "],
            &["--", "--verbose"],
            &["do the task"],
        ] {
            let found = parse(&strings(args), Some("opus"));
            assert_eq!(found.extra, strings(args), "{args:?}");
            let nothing = Settings {
                extra: strings(args),
                ..Settings::default()
            };
            assert_eq!(found, nothing, "{args:?}");
        }
    }

    #[test]
    fn an_existing_agent_is_read_and_rebuilt_with_the_same_meaning() {
        let args = strings(&[
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--append-system-prompt",
            "Be brief.",
            "--allowed-tools",
            "Bash(git *)",
            "--permission-mode",
            "acceptEdits",
        ]);
        let found = parse(&args, Some("opus"));
        assert!(found.edit_files && found.run_commands);
        assert!(!found.aurora_tools && !found.strict_mcp);
        assert!(!found.pass_model, "the model was not passed before");
        assert_eq!(
            found.extra,
            strings(&["--append-system-prompt", "Be brief."])
        );
        let built = build(&found, Some("opus")).unwrap();
        assert!(!built.contains(&"--model".to_string()));
        assert_eq!(parse(&built, Some("opus")), found);
    }

    #[test]
    fn behind_a_double_dash_ours_go_first() {
        let settings = Settings {
            extra: strings(&["--", "text"]),
            ..Settings::default()
        };
        let built = build(&settings, None).unwrap();
        assert_eq!(built[0], "-p");
        assert_eq!(built[4..], strings(&["--", "text"]));
    }

    #[test]
    fn the_shown_line_quotes_and_names_what_the_runner_adds() {
        assert_eq!(
            command_line("claude", &strings(&["-p", "Bash(git *)"])),
            "claude -p \"Bash(git *)\" --mcp-config <the run's file>"
        );
        assert_eq!(
            command_line("claude", &strings(&["--mcp-config", "a.json"])),
            "claude --mcp-config a.json"
        );
    }
}
