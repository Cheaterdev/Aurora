//! The agent form's Claude Code settings, and the address the script asks to
//! turn them into arguments (so the rules live in one tested place). It reads
//! and stores nothing: saving goes through the API as before.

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
        label.label.check {
            input.input type="checkbox" name=(name) checked[checked];
            " " (label)
        }
    }
}

/// The settings block. `agent` is `None` on the create form; `default_context`
/// is the agent's.
pub fn fields(agent: Option<&Agent>, default_context: Option<&str>) -> Markup {
    let private = agent.and_then(|a| a.private.as_ref());
    let shown = private.is_some_and(|p| is_claude(&p.command));
    let found = private.map_or_else(Settings::for_new_agent, |p| {
        claude_args::parse(&p.args, p.model.as_deref())
    });
    let line = private
        .filter(|_| shown)
        .map(|p| claude_args::command_line(&p.command, &p.args));
    let single = agent.is_some_and(|a| a.context_mode == "single");
    let instructed = private.is_some_and(|p| !p.instructions.trim().is_empty());
    html! {
        div.claude-settings data-claude hidden[!shown]
            data-stored=[shown.then_some("true")]
            data-workdir=(found.add_workdir) {
            fieldset.fieldset.checks {
                legend data-variant="legend" { "Claude Code settings" }
                p.hint {
                    "Always applied: print mode and streaming JSON output "
                    "(" code { "-p --output-format stream-json --verbose" } "). "
                    "Cost, output and sessions need them."
                }
                (check("claude_edit", found.edit_files, "Edit files without asking"))
                (check("claude_aurora", found.aurora_tools, "Use Aurora's tools without asking"))
                (check("claude_strict", found.strict_mcp,
                    "Use only Aurora's tool connection (and any given in the extra arguments)"))
                (check("claude_run", found.run_commands, "Run commands"))
                div.field {
                    label.label for="a-patterns" { "Allowed command patterns, one per line" }
                    textarea.textarea #a-patterns name="claude_patterns" rows="3" spellcheck="false"
                        placeholder="cargo test *" disabled[!found.run_commands] {
                        "\n" (found.patterns.join("\n"))
                    }
                }
                div.field {
                    label.label for="a-folders" { "Extra folders the agent may access, one per line" }
                    textarea.textarea #a-folders name="claude_folders" rows="2" spellcheck="false" {
                        "\n" (found.folders.join("\n"))
                    }
                }
                (check("claude_model", found.pass_model, "Pass the Model field to the program"))
                label.label.check {
                    input.input type="checkbox" name="claude_session"
                        checked[single || default_context.is_some()] disabled[single]
                        aria-describedby="a-session-hint";
                    " Keep one session between runs"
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
                    "the working copy as an extra folder. Context rules still apply."
                }
                div.field {
                    label.label for="a-extra" { "Extra arguments, one per line" }
                    textarea.textarea #a-extra name="extra_args" rows="3" spellcheck="false" {
                        "\n" (found.extra.join("\n"))
                    }
                }
            }
            div.field {
                span.label #a-line-label { "Command line of a run" }
                pre.prompt-text #a-line aria-labelledby="a-line-label" aria-live="polite"
                    tabindex="0" {
                    (line.unwrap_or_default())
                }
                p.claude-note #a-line-msg role="alert" {}
                p.hint {
                    "A run that continues a session also gets " code { "--resume" } ". "
                    code { "{workdir}" } " stands for the run's working copy."
                }
            }
            p.claude-note #a-instructions-warning role="status" hidden[!instructed] {
                "The Instructions field is not empty, so it replaces the built-in first "
                "message with your text: the program gets the card only if the text puts it "
                "there. "
                @if agent.is_some() {
                    a href="#prompt" { "Preview the message" } "."
                } @else {
                    "After creating the agent, preview the message on its page."
                }
            }
        }
    }
}
