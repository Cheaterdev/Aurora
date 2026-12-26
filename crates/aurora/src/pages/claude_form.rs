//! The Claude Code settings of an agent team, and the address the script asks
//! to turn them into arguments (so the rules live in one tested place). It
//! reads and stores nothing: saving goes through the API.
//!
//! The settings sit in several sections of the team window. Each part carries
//! `data-claude`, which the script hides for another program.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use aurora_store::agents::Agent;

use crate::claude_args::{self, Settings};
use crate::runner::is_claude;

#[derive(Deserialize)]
pub struct Wanted {
    command: String,
    model: Option<String>,
    #[serde(flatten)]
    settings: Settings,
}

pub async fn compose(Json(wanted): Json<Wanted>) -> Response {
    match claude_args::build(&wanted.settings, wanted.model.as_deref()) {
        Ok(args) => {
            let line = claude_args::command_line(&wanted.command, &args);
            Json(json!({ "args": args, "command_line": line })).into_response()
        }
        Err(error) => (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response(),
    }
}

fn check(name: &str, checked: bool, label: &str) -> Markup {
    html! {
        label.window-check {
            input.input type="checkbox" role="switch" name=(name) checked[checked];
            (label)
        }
    }
}

fn shown(agent: &Agent) -> bool {
    agent
        .private
        .as_ref()
        .is_some_and(|p| is_claude(&p.command))
}

fn found(agent: &Agent) -> Settings {
    agent
        .private
        .as_ref()
        .map_or_else(Settings::for_new_agent, |p| {
            claude_args::parse(&p.args, p.model.as_deref())
        })
}

/// Whether the stored arguments already pass the working copy as a folder.
pub fn adds_workdir(agent: &Agent) -> bool {
    found(agent).add_workdir
}

/// What the program may do on the machine.
pub fn rights(agent: &Agent) -> Markup {
    let claude = shown(agent);
    let found = found(agent);
    html! {
        p.meta data-plain hidden[claude] {
            "Another program takes these as arguments, under Engine."
        }
        div.claude-settings data-claude hidden[!claude] {
            p.hint {
                "Claude Code settings. Always applied: print mode and streaming JSON output "
                "(" code { "-p --output-format stream-json --verbose" } "). "
                "Cost, output and sessions need them."
            }
            (check("claude_edit", found.edit_files, "Edit files without asking"))
            (check("claude_aurora", found.aurora_tools, "Use Aurora's tools without asking"))
            (check("claude_commit", found.commit, "Commit its work (git add and git commit)"))
            (check("claude_run", found.run_commands, "Run commands"))
            div.field {
                label.label for="a-patterns" { "Allowed command patterns, one per line" }
                textarea.textarea.mono #a-patterns name="claude_patterns" rows="3" spellcheck="false"
                    placeholder="cargo test *" disabled[!found.run_commands] {
                    "\n" (found.patterns.join("\n"))
                }
                p.hint { "Used when Run commands is on." }
            }
            div.field {
                label.label for="a-folders" { "Extra folders the agent may access, one per line" }
                textarea.textarea.mono #a-folders name="claude_folders" rows="2" spellcheck="false" {
                    "\n" (found.folders.join("\n"))
                }
            }
        }
    }
}

/// "Keep one session between runs", which is the agent's default context.
pub fn session(agent: &Agent, default_context: Option<&str>) -> Markup {
    let claude = shown(agent);
    let single = agent.context_mode == "single";
    html! {
        p.meta data-plain hidden[claude] { "Only Claude Code keeps a session here." }
        div.claude-settings data-claude hidden[!claude] {
            label.window-check {
                input.input type="checkbox" role="switch" name="claude_session"
                    checked[single || default_context.is_some()] disabled[single]
                    aria-describedby="a-session-hint";
                "Keep one session between runs"
            }
            p.hint #a-session-hint {
                @if single {
                    "This agent has a single context, so it always keeps one session. "
                } @else if let Some(name) = default_context {
                    "The default context is \"" (name) "\". "
                } @else {
                    "Sets the agent's default context. "
                }
                "The session grows with every run, and each run costs more. Such a run "
                "starts in the context's folder, so changing these settings also passes "
                "the working copy as an extra folder. Context rules set through the API still apply."
            }
        }
    }
}

/// The settings few change, and the command line they make.
pub fn more(agent: &Agent) -> Markup {
    let claude = shown(agent);
    let found = found(agent);
    let line = agent
        .private
        .as_ref()
        .filter(|_| claude)
        .map(|p| claude_args::command_line(&p.command, &p.args));
    html! {
        div.claude-settings data-claude hidden[!claude] {
            details.claude-more {
                summary { "More Claude Code settings" }
                (check("claude_strict", found.strict_mcp,
                    "Use only Aurora's tool connection (and any given in the extra arguments)"))
                (check("claude_model", found.pass_model, "Pass the Model field to the program"))
                div.field {
                    label.label for="a-extra" { "Extra arguments, one per line" }
                    textarea.textarea.mono #a-extra name="extra_args" rows="3" spellcheck="false" {
                        "\n" (found.extra.join("\n"))
                    }
                }
                div.field {
                    span.label #a-line-label { "Command line of a run" }
                    pre.prompt-text #a-line aria-labelledby="a-line-label" aria-live="polite"
                        tabindex="0" {
                        (line.unwrap_or_default())
                    }
                    p.hint {
                        "A run that continues a session also gets " code { "--resume" } ". "
                        code { "{workdir}" } " stands for the run's working copy."
                    }
                }
            }
            p.claude-note #a-line-msg role="alert" {}
        }
    }
}

/// Said while the team has instructions of its own, which replace the built-in
/// first message.
pub fn instructions_warning(agent: &Agent, preview: &str) -> Markup {
    let instructed = agent
        .private
        .as_ref()
        .is_some_and(|p| !p.instructions.trim().is_empty());
    html! {
        div.claude-settings data-claude hidden[!shown(agent)] {
            p.claude-note #a-instructions-warning role="status" hidden[!instructed] {
                "The Instructions field is not empty, so it replaces the built-in first "
                "message with your text: the program gets the card only if the text puts it "
                "there. "
                button.btn data-variant="link" type="button" data-action="open-dialog"
                    data-dialog=(preview) aria-controls=(preview) { "Preview the message" }
            }
        }
    }
}
