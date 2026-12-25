//! Markup of the validation pages (see `validation.rs`). Names, commands and
//! output are untrusted text; maud escapes them. Every form is in a dialog; a
//! refused one comes back open, with the reason and what was typed.

use aurora_store::test_definitions::{CostClass, DEFAULT_TIMEOUT_SECONDS, TestDefinition};
use aurora_store::validation_policy::{EffectivePolicy, Level, Source, Trigger};
use aurora_store::validation_runs::{MAX_LISTED, RECENT_RUNS, Recent, State, ValidationRun};
use maud::{Markup, html};

use super::contexts::fresh_request_id;
use super::dashboard_view::quiet;
use super::forms::flash;
use super::runs_view::{ICON_CHECK, ICON_X};
use super::time::when_tag;
use super::validation::{Fields, PageData, RunData, Tab};
use super::view::{Frame, duration_text, layout};
use super::workflow_editor_view::ICON_BACK;
use super::{listing, shell};

fn trigger_name(trigger: Trigger) -> &'static str {
    match trigger {
        Trigger::Revision => "New revision",
        Trigger::TaskCompletion => "Card completion",
        Trigger::InitiativeCompletion => "Initiative completion",
        Trigger::Manual => "By hand",
        Trigger::Workflow => "Workflow",
    }
}

fn trigger_icon(trigger: Trigger) -> &'static str {
    match trigger {
        Trigger::Revision => listing::ICON_BRANCH,
        Trigger::TaskCompletion => ICON_CHECK,
        Trigger::InitiativeCompletion => listing::ICON_FLAG,
        Trigger::Manual => listing::ICON_HAND,
        Trigger::Workflow => listing::ICON_FLOW,
    }
}

fn request_id() -> Markup {
    html! { input type="hidden" name="request_id" value=(fresh_request_id()); }
}

/// The refused fields, when they belong to the form `id`.
fn drafted<'a>(data: &'a PageData, id: &str) -> Option<&'a Fields> {
    (data.draft.get("form") == Some(id)).then_some(&data.draft)
}

fn lines_of<'a>(items: impl Iterator<Item = &'a String>) -> String {
    items.map(String::as_str).collect::<Vec<_>>().join("\n")
}

/// The command as the form takes it: a program path with spaces is quoted.
/// Spaces without a path before them are a command line saved as one name,
/// which is left bare so that saving it is refused.
fn command_lines(command: &[String]) -> String {
    let mut lines = command.to_vec();
    if let Some(program) = lines.first_mut()
        && let Some((head, _)) = program.split_once(char::is_whitespace)
        && head.contains(['/', '\\'])
    {
        *program = format!("\"{program}\"");
    }
    lines_of(lines.iter())
}

/// Whether the line-per-item form can hold the definition without changing it.
fn editable_here(def: &TestDefinition) -> bool {
    let broken = |text: &String| text.contains(['\n', '\r']);
    !def.command.iter().any(broken)
        && !def.env.values().any(broken)
        && def.command.last().is_some_and(|last| !last.is_empty())
}

/// "10 min", "1 h", "90 s": a time limit.
fn limit_text(seconds: i64) -> String {
    match seconds {
        s if s >= 3600 && s % 3600 == 0 => format!("{} h", s / 3600),
        s if s >= 60 && s % 60 == 0 => format!("{} min", s / 60),
        s => format!("{s} s"),
    }
}

/// How long a run took, with tenths while it is under a minute.
fn took_text(ms: i64) -> String {
    if ms < 60_000 {
        format!("{:.1} s", ms as f64 / 1000.0)
    } else {
        duration_text(ms)
    }
}

/// The round mark of a result: colour, shape and a word for it.
fn state_mark(state: Option<State>) -> Markup {
    let (end, icon, word) = match state {
        Some(State::Running) => {
            return html! {
                span.val-mark title="Running" {
                    span.dash-spin.work-spin aria-hidden="true" {}
                    span.sr-only { "Running" }
                }
            };
        }
        Some(State::Passed) => ("ok", ICON_CHECK, "Passed"),
        Some(State::Failed) => ("failed", ICON_X, "Failed"),
        Some(State::Inconclusive) => ("stopped", listing::ICON_QUESTION, "Inconclusive"),
        Some(State::Queued) => ("canceled", listing::ICON_CLOCK, "Queued"),
        None => ("never", listing::ICON_MINUS, "Not run yet"),
    };
    html! {
        span.val-mark.dash-end data-end=(end) title=(word) {
            (shell::icon(icon))
            span.sr-only { (word) }
        }
    }
}

fn state_badge(state: State) -> Markup {
    let variant = match state {
        State::Passed => "secondary",
        State::Queued | State::Running | State::Inconclusive => "outline",
        State::Failed => "destructive",
    };
    html! { span.badge data-variant=(variant) { (state.as_str()) } }
}

fn card_head(id: &str, title: &str, tools: Markup) -> Markup {
    html! {
        header {
            h2 id=(id) { (title) }
            (tools)
        }
    }
}

fn open_button(dialog: &str, variant: &str, small: bool, icon: &str, words: &str) -> Markup {
    html! {
        button.btn data-variant=(variant) data-size=[small.then_some("sm")] type="button"
            data-action="open-dialog" data-dialog=(dialog) aria-controls=(dialog) {
            (shell::icon(icon)) (words)
        }
    }
}

/// A dialog around a form that posts to `action`.
struct FormDialog<'a> {
    id: &'a str,
    title: &'a str,
    about: &'a str,
    action: &'a str,
    busy: &'a str,
    fields: Markup,
    /// Left of Cancel.
    remove: Option<Markup>,
    submit: Markup,
}

fn form_dialog(data: &PageData, dialog: FormDialog<'_>) -> Markup {
    let id = dialog.id;
    let error = drafted(data, id).and(data.error.as_deref());
    html! {
        dialog.dialog id=(id) aria-labelledby={ (id) "-title" } aria-describedby={ (id) "-about" }
            data-open-on-load[error.is_some()] {
            form method="post" action=(dialog.action) data-busy=(dialog.busy) {
                (listing::dialog_parts(id, dialog.title, dialog.about, html! {
                    section {
                        (request_id())
                        input type="hidden" name="form" value=(id);
                        @if let Some(error) = error { p.form-error role="alert" { (error) } }
                        (dialog.fields)
                    }
                    footer {
                        (listing::cancel())
                        (dialog.submit)
                        // Last, though drawn first: Enter presses the first submit button.
                        @if let Some(remove) = dialog.remove { (remove) }
                    }
                }))
            }
        }
    }
}

// ---- tests ----

fn text_lines(id: &str, name: &str, value: &str, rows: u8, sample: &str, hint: &str) -> Markup {
    html! {
        textarea.textarea.mono id=(id) name=(name) rows=(rows) spellcheck="false" placeholder=(sample)
            required[name == "command"] aria-describedby={ (id) "-hint" } {
            // A parser drops the first line break of a textarea.
            @if value.starts_with('\n') { "\n" }
            (value)
        }
        p.hint id={ (id) "-hint" } { (hint) }
    }
}

/// The time limits offered; a stored one that is not among them is added.
const LIMITS: [i64; 8] = [60, 300, 600, 900, 1800, 3600, 7200, 21600];

fn definition_fields(data: &PageData, id: &str, def: Option<&TestDefinition>) -> Markup {
    let draft = drafted(data, id);
    let value = |name: &str, stored: String| {
        draft
            .and_then(|d| d.get(name))
            .map_or(stored, str::to_string)
    };
    let name = value("name", def.map(|d| d.name.clone()).unwrap_or_default());
    let command = value(
        "command",
        def.map(|d| command_lines(&d.command)).unwrap_or_default(),
    );
    let dir = value("dir", def.map(|d| d.dir.clone()).unwrap_or_default());
    let env = value(
        "env",
        def.map(|d| {
            let lines: Vec<String> = d.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
            lines.join("\n")
        })
        .unwrap_or_default(),
    );
    let stored = def.map_or(DEFAULT_TIMEOUT_SECONDS, |d| d.timeout_seconds);
    let timeout = value("timeout", stored.to_string())
        .parse()
        .unwrap_or(stored);
    let mut limits = LIMITS.to_vec();
    if !limits.contains(&timeout) {
        limits.push(timeout);
        limits.sort_unstable();
    }
    let cost = value(
        "cost",
        def.map_or(CostClass::Normal, |d| d.cost_class)
            .as_str()
            .to_string(),
    );
    let areas = value(
        "areas",
        def.map(|d| lines_of(d.areas.iter())).unwrap_or_default(),
    );
    html! {
        div.field {
            label.label for={ (id) "-name" } { "Name" }
            input.input id={ (id) "-name" } name="name" value=(name) required maxlength="100"
                placeholder="unit" autocomplete="off";
        }
        div.field {
            label.label for={ (id) "-command" } { "Command" }
            (text_lines(&format!("{id}-command"), "command", &command, 3, "cargo\ntest\n--workspace",
                "The program on the first line, then one argument per line. Quote a program path \
                 that has spaces. No shell is used."))
        }
        div.val-two {
            div.field {
                label.label for={ (id) "-dir" } { "Working folder" }
                input.input.mono id={ (id) "-dir" } name="dir" value=(dir) maxlength="1000"
                    spellcheck="false" autocomplete="off" placeholder="Repository root";
            }
            div.field {
                label.label for={ (id) "-timeout" } { "Time limit" }
                select.select id={ (id) "-timeout" } name="timeout" {
                    @for seconds in limits {
                        option value=(seconds) selected[seconds == timeout] { (limit_text(seconds)) }
                    }
                }
            }
        }
        fieldset.field {
            legend.label { "Cost" }
            div.val-seg {
                @for (class, words) in [("cheap", "Cheap"), ("normal", "Normal"), ("expensive", "Expensive")] {
                    label { input type="radio" name="cost" value=(class) checked[cost == class]; span { (words) } }
                }
            }
        }
        div.field {
            label.label for={ (id) "-areas" } { "Paths" }
            (text_lines(&format!("{id}-areas"), "areas", &areas, 2, "src/ui\n@store",
                "What the test is about: paths or @names, one per line. Workflows decide when it runs."))
        }
        details.val-more open[!env.is_empty()] {
            summary { "Environment" }
            div.field {
                label.sr-only for={ (id) "-env" } { "Environment" }
                (text_lines(&format!("{id}-env"), "env", &env, 2, "RUST_LOG=warn",
                    "One NAME=value per line. Everyone who can read the project sees these."))
            }
        }
    }
}

fn new_definition_dialog(data: &PageData) -> Markup {
    let id = "definition-new";
    form_dialog(
        data,
        FormDialog {
            id,
            title: "New test",
            about: "A command Aurora runs on a card's newest revision.",
            action: &format!("/p/{}/validation/definitions", data.project.key),
            busy: "Saving\u{2026}",
            fields: definition_fields(data, id, None),
            remove: None,
            submit: html! { button.btn type="submit" { "Add test" } },
        },
    )
}

fn definition_dialog(data: &PageData, def: &TestDefinition) -> Markup {
    let id = format!("definition-{}", def.id);
    let base = format!("/p/{}/validation/definitions/{}", data.project.key, def.id);
    let removal = format!("{base}/remove");
    let editable = editable_here(def);
    let action = if editable {
        format!("{base}/save")
    } else {
        removal.clone()
    };
    form_dialog(
        data,
        FormDialog {
            id: &id,
            title: &format!("Edit {}", def.name),
            about: "A command Aurora runs on a card's newest revision.",
            action: &action,
            busy: "Saving\u{2026}",
            fields: if editable {
                definition_fields(data, &id, Some(def))
            } else {
                html! {
                    p.hint {
                        "This test has line breaks or an empty last argument, which this form "
                        "cannot hold. Edit it through the API."
                    }
                }
            },
            remove: Some(html! {
                button.btn.val-remove data-variant="ghost" type="submit" formaction=(removal) formnovalidate
                    data-confirm={ "Remove the test " (def.name) "? Its results stay." } {
                    (shell::icon(listing::ICON_TRASH)) "Remove"
                }
            }),
            submit: html! {
                @if editable { button.btn type="submit" { "Save test" } }
            },
        },
    )
}

/// The last ten results as a strip, oldest first; empty places are grey.
fn history(recent: &[Recent]) -> Markup {
    let ended: Vec<State> = recent
        .iter()
        .map(|r| r.state)
        .filter(|state| !matches!(state, State::Queued | State::Running))
        .collect();
    let of = |state: State| ended.iter().filter(|s| **s == state).count();
    let words = format!(
        "Last results: {} passed, {} failed, {} inconclusive",
        of(State::Passed),
        of(State::Failed),
        of(State::Inconclusive)
    );
    let places = usize::try_from(RECENT_RUNS).unwrap_or(0);
    html! {
        svg.val-history.val-wide viewBox="0 0 97 18" role="img" aria-label=(words) {
            title { (words) }
            @for place in 0..places {
                @let class = match ended.get(places - 1 - place) {
                    Some(State::Passed) => "dash-ok",
                    Some(State::Failed) => "val-bad",
                    Some(_) => "val-odd",
                    None => "dash-track",
                };
                rect class=(class) x=(place * 10) y="0" width="7" height="18" rx="2" {}
            }
        }
    }
}

/// How the newest run of a test stands, in words.
fn latest_text(now: i64, latest: Option<&Recent>) -> Markup {
    let Some(run) = latest else {
        return html! { "not run yet" };
    };
    match run.state {
        State::Running => {
            html! { "running for " (duration_text(now - run.started.unwrap_or(run.created))) }
        }
        State::Queued => html! { "queued " (when_tag(run.created)) },
        ended => {
            html! { (ended.as_str()) " " (when_tag(run.finished.unwrap_or(run.created))) }
        }
    }
}

fn definition_row(data: &PageData, def: &TestDefinition) -> Markup {
    let recent = data
        .overview
        .recent
        .get(&def.id)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let latest = recent.first();
    let dialog = format!("definition-{}", def.id);
    html! {
        li data-definition=(def.name) {
            (state_mark(latest.map(|run| run.state)))
            div.val-what {
                @if data.manage {
                    button.val-open type="button" data-action="open-dialog" data-dialog=(dialog)
                        aria-controls=(dialog) { (def.name) }
                } @else {
                    span.val-name { (def.name) }
                }
                span.val-command title=(def.command.join(" ")) {
                    (def.command.join(" "))
                    @if !def.dir.is_empty() { " \u{b7} in " (def.dir) }
                }
            }
            div.val-chips.val-wide {
                @if def.areas.is_empty() { span.val-chip { "whole project" } }
                @for area in &def.areas { span.val-chip.mono { (area) } }
            }
            (history(recent))
            span.val-fact.val-wide {
                (def.cost_class.as_str()) " \u{b7} " (limit_text(def.timeout_seconds))
            }
            span.val-fact data-bad[latest.is_some_and(|run| run.state == State::Failed)] {
                (latest_text(data.now, latest))
            }
            @if data.manage {
                (listing::menu(&format!("{dialog}-menu"), &def.name, html! {
                    button role="menuitem" type="button" data-action="open-dialog" data-dialog=(dialog) {
                        (shell::icon(listing::ICON_EDIT)) "Edit"
                    }
                    button role="menuitem" type="button" data-action="open-dialog" data-dialog="run-now"
                        data-fill-definition=(def.id) {
                        (shell::icon(listing::ICON_PLAY)) "Run now"
                    }
                }))
            }
        }
    }
}

fn tests_panel(data: &PageData) -> Markup {
    let empty = data.definitions.is_empty();
    let new = |icon| open_button("definition-new", "primary", true, icon, "New test");
    html! {
        section.card.dash-card aria-labelledby="val-tests-h" {
            (card_head("val-tests-h", "Tests", html! {
                @if data.manage && !empty { (new(listing::ICON_PLUS)) }
            }))
            section {
                @if empty {
                    (quiet(listing::ICON_TERMINAL, html! {
                        strong { "No tests yet" }
                        "A test is a command Aurora runs on a card's newest revision, such as "
                        code { "cargo test" } "."
                        @if data.manage { span.val-first { (new(listing::ICON_PLUS)) } }
                    }))
                } @else {
                    ul.val-rows.val-tests {
                        @for def in &data.definitions { (definition_row(data, def)) }
                    }
                }
            }
        }
    }
}

// ---- what runs for a card ----

/// A required test: solid when it runs, dashed when it waits.
fn test_chip(name: &str, later: Option<Trigger>) -> Markup {
    match later {
        None => html! { span.val-test { (name) } },
        Some(to) => html! {
            span.val-test data-later title={ "Waits for " (trigger_name(to).to_lowercase()) } {
                (shell::icon(listing::ICON_CLOCK)) (name) " \u{2192} "
                (trigger_name(to).to_lowercase().trim_end_matches(" completion"))
            }
        },
    }
}

fn source_text(from: &Source) -> String {
    let scope = match from.level {
        Level::Project => "the project".to_string(),
        Level::Area => format!("path {}", from.area.as_deref().unwrap_or_default()),
        Level::Task => "this card".to_string(),
    };
    match &from.workflow {
        Some(name) => format!("workflow {name}, for {scope}"),
        None => scope,
    }
}

fn flow(policy: &EffectivePolicy) -> Markup {
    html! {
        ol.val-flow {
            @for step in &policy.triggers {
                li {
                    span.val-flow-mark aria-hidden="true" { (shell::icon(trigger_icon(step.trigger))) }
                    div {
                        h3 { (trigger_name(step.trigger)) }
                        @if step.run.is_empty() && step.postponed.is_empty() {
                            p.hint { "Nothing" }
                        }
                        @for due in &step.run {
                            p {
                                (test_chip(&due.definition, None))
                                span.hint {
                                    "from " (source_text(&due.from))
                                    @if let Some(from) = due.postponed_from {
                                        ", waited since " (trigger_name(from).to_lowercase())
                                    }
                                }
                            }
                        }
                        @for later in &step.postponed {
                            p {
                                (test_chip(&later.definition, Some(later.to)))
                                span.hint { "from " (source_text(&later.from)) }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// "Check a task": what the workflows require of one task or area.
fn check_dialog(data: &PageData) -> Markup {
    let key = &data.project.key;
    let asked = !data.asked.is_empty();
    let about = "What the workflows require of the project, the card's paths and the card itself.";
    html! {
        dialog.dialog #check aria-labelledby="check-title" aria-describedby="check-about"
            data-open-on-load[asked] {
            div {
                (listing::dialog_parts("check", "What runs for a card", about, html! {
                    section {
                        form.val-check method="get" action={ "/p/" (key) "/validation" } {
                            div.field {
                                label.label for="check-what" { "Card or path" }
                                input.input.mono #check-what name="check" value=(data.asked) required
                                    placeholder={ (key) "-14 or @store" } spellcheck="false" autocomplete="off";
                            }
                            button.btn data-variant="outline" type="submit" { "Show" }
                        }
                        @if let Some(error) = &data.lookup_error {
                            p.form-error role="alert" { (error) }
                        }
                        @if let Some(policy) = &data.effective {
                            p.val-touches {
                                @if let Some(number) = data.task {
                                    a href={ "/p/" (key) "/" (number) } { (key) "-" (number) }
                                    @if policy.areas.is_empty() { " declares no path" } @else { " touches" }
                                } @else { "Work in" }
                                @for area in &policy.areas { " " span.val-chip.mono { (area) } }
                            }
                            (flow(policy))
                        }
                    }
                    footer { button.btn type="button" data-action="close-dialog" { "Done" } }
                }))
            }
        }
    }
}

// ---- results ----

fn trigger_words(run: &ValidationRun) -> &'static str {
    run.trigger.map_or("By hand", trigger_name)
}

/// The task, the tested revision and what else says how the run went.
fn run_meta(key: &str, run: &ValidationRun, title: &str) -> Markup {
    let short: String = run.revision.chars().take(12).collect();
    html! {
        a href={ "/p/" (key) "/" (run.number) } { (key) "-" (run.number) }
        " " (title) " \u{b7} revision " code title=(run.revision) { (short) }
    }
}

fn again(key: &str, run: &ValidationRun, button: Markup) -> Markup {
    html! {
        form id={ "again-" (run.id) } method="post" action={ "/p/" (key) "/validation/run" } data-busy="Queuing\u{2026}" {
            (request_id())
            input type="hidden" name="definition" value=(run.definition.id);
            input type="hidden" name="revision_id" value=(run.revision_id);
            (button)
        }
    }
}

fn run_row(data: &PageData, run: &ValidationRun) -> Markup {
    let key = &data.project.key;
    let page = format!("/p/{key}/validation/runs/{}", run.id);
    let title = data
        .titles
        .get(&run.number)
        .map(String::as_str)
        .unwrap_or_default();
    // For the All / Failed / Running buttons.
    let group = match run.state {
        State::Failed | State::Inconclusive => "failed",
        State::Queued | State::Running => "running",
        State::Passed => "passed",
    };
    html! {
        li data-run=(run.id) data-state=(run.state.as_str()) data-group=(group) {
            (state_mark(Some(run.state)))
            div.val-what {
                a.val-open href=(page) { (run.definition.name) }
                span.val-meta {
                    (run_meta(key, run, title))
                    @if run.state == State::Failed {
                        @if let Some(code) = run.exit_code { " \u{b7} exit code " (code) }
                    }
                    @if let Some(note) = &run.note { " \u{b7} " (note) }
                }
            }
            span.val-chip.val-wide { (trigger_words(run)) }
            span.val-fact.val-wide {
                @match (run.duration_ms, run.state, run.started) {
                    (Some(ms), ..) => (took_text(ms)),
                    (None, State::Running, Some(started)) => (duration_text(data.now - started)),
                    _ => "\u{2013}",
                }
            }
            span.val-fact { (when_tag(run.finished.unwrap_or(run.created))) }
            (listing::menu(&format!("run-{}-menu", run.id), &run.definition.name, html! {
                a role="menuitem" href=(page) { (shell::icon(listing::ICON_LOG)) "Output" }
                @if data.manage {
                    button role="menuitem" type="submit" form={ "again-" (run.id) } {
                        (shell::icon(listing::ICON_ROTATE)) "Run again"
                    }
                }
            }))
            @if data.manage { div hidden { (again(key, run, html! {})) } }
        }
    }
}

/// The newest ended result of each test that has one, by the test's name.
fn verdicts(data: &PageData) -> Vec<(&str, State)> {
    data.definitions
        .iter()
        .filter_map(|def| {
            let ended = data
                .overview
                .recent
                .get(&def.id)?
                .iter()
                .find(|run| !matches!(run.state, State::Queued | State::Running))?;
            Some((def.name.as_str(), ended.state))
        })
        .collect()
}

fn figures(data: &PageData) -> Markup {
    let verdicts = verdicts(data);
    let passing = verdicts.iter().filter(|(_, s)| *s == State::Passed).count();
    let not: Vec<&str> = verdicts
        .iter()
        .filter(|(_, s)| *s != State::Passed)
        .map(|(name, _)| *name)
        .collect();
    let never = data.definitions.len() - verdicts.len();
    let seen = &data.overview;
    let total = seen.passed + seen.failed + seen.inconclusive + seen.unfinished;
    let parts: Vec<String> = [
        (seen.passed, "passed"),
        (seen.failed, "failed"),
        (seen.inconclusive, "inconclusive"),
        (seen.unfinished, "not finished"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, word)| format!("{n} {word}"))
    .collect();
    html! {
        ul.dash-figures.val-figures {
            li.card.dash-figure {
                span.dash-figure-top { "Passing now" }
                strong { (passing) " of " (data.definitions.len()) }
                p.dash-sub {
                    @if let [first, rest @ ..] = not.as_slice() {
                        (first)
                        @if !rest.is_empty() { " and " (rest.len()) " more" }
                        " did not pass last"
                    } @else if never > 0 {
                        (never) " not run yet"
                    } @else {
                        "Every test passed last"
                    }
                }
            }
            li.card.dash-figure {
                span.dash-figure-top { "Runs, last 14 days" }
                strong { (total) }
                p.dash-sub {
                    @if parts.is_empty() { "None" } @else { (parts.join(" \u{b7} ")) }
                }
            }
            li.card.dash-figure {
                span.dash-figure-top { "Typical time" }
                @if let Some(ms) = seen.typical_ms {
                    strong { (took_text(ms)) }
                } @else {
                    strong.not-reported { "No result yet" }
                }
                p.dash-sub {
                    @if let Some((name, ms)) = &seen.longest {
                        "longest: " (name) ", " (took_text(*ms))
                    } @else { "In the last 14 days" }
                }
            }
        }
    }
}

fn results_panel(data: &PageData) -> Markup {
    let any = |group: &[State]| data.runs.iter().any(|run| group.contains(&run.state));
    let filters = [
        ("all", "All", true),
        (
            "failed",
            "Failed",
            any(&[State::Failed, State::Inconclusive]),
        ),
        ("running", "Running", any(&[State::Queued, State::Running])),
    ];
    html! {
        @if !data.runs.is_empty() { (figures(data)) }
        section.card.dash-card aria-labelledby="val-results-h" {
            (card_head("val-results-h", "Results", html! {
                @if !data.runs.is_empty() {
                    div.button-group role="group" aria-label="Results shown" {
                        @for (group, words, enabled) in filters {
                            @let on = group == "all";
                            button.btn data-variant=(if on { "secondary" } else { "outline" }) data-size="sm" type="button"
                                data-result-group=(group) aria-pressed=(on.to_string()) disabled[!enabled] { (words) }
                        }
                    }
                }
            }))
            section {
                @if data.runs.is_empty() {
                    (quiet(listing::ICON_PLAY, html! {
                        strong { "Nothing has run yet" }
                        "Results show here when a workflow requires a test, or when you press Run now."
                    }))
                } @else {
                    ul.val-rows.val-results data-show="all" {
                        @for run in &data.runs { (run_row(data, run)) }
                    }
                }
            }
        }
    }
}

fn run_now_dialog(data: &PageData) -> Markup {
    let id = "run-now";
    let key = &data.project.key;
    let draft = drafted(data, id);
    let typed = |name: &str| draft.and_then(|d| d.get(name)).unwrap_or_default();
    let chosen = typed("definition");
    let by_hand = data.by_hand.join(", ");
    form_dialog(
        data,
        FormDialog {
            id,
            title: "Run now",
            about: "Runs on the card's newest revision.",
            action: &format!("/p/{key}/validation/run"),
            busy: "Queuing\u{2026}",
            fields: html! {
                @if data.project.repo_path.is_none() {
                    p.hint {
                        "This project has no repository to run tests on. "
                        a href={ "/p/" (key) "/settings/repository" } { "Set the repository" }
                    }
                }
                div.field {
                    label.label for="run-now-task" { "Card" }
                    input.input.mono #run-now-task name="number" required autocomplete="off"
                        spellcheck="false" placeholder={ (key) "-14" } value=(typed("number"));
                }
                div.field {
                    label.label for="run-now-what" { "What to run" }
                    select.select #run-now-what name="definition" {
                        option value="manual" {
                            "What is required By hand"
                            @if !by_hand.is_empty() { " (" (by_hand) ")" }
                        }
                        @for def in &data.definitions {
                            option value=(def.id) selected[chosen == def.id.to_string()] { (def.name) }
                        }
                    }
                }
            },
            remove: None,
            submit: html! {
                button.btn type="submit" { (shell::icon(listing::ICON_PLAY)) "Run" }
            },
        },
    )
}

// ---- the page ----

fn how_dialog() -> Markup {
    let steps = [
        (
            listing::ICON_TERMINAL,
            "Tests are commands",
            "Each one runs in a fresh copy of the card's newest revision. Exit code 0 passes.",
        ),
        (
            listing::ICON_ZAP,
            "Workflows say when",
            "A workflow can require tests on a new revision, before a card is done, when an \
             initiative is done, or by hand: for the project, a path or one card.",
        ),
        (
            listing::ICON_CHECK_ALL,
            "Results can hold work back",
            "With the project's validation gate on, a change is not integrated until what is \
             required of it has passed.",
        ),
    ];
    html! {
        dialog.dialog #val-how aria-labelledby="val-how-title" aria-describedby="val-how-about" {
            div {
                (listing::dialog_parts("val-how", "How validation works",
                    "Aurora checks a card's work by running commands on it.", html! {
                    section {
                        ol.val-steps {
                            @for (icon, title, text) in steps {
                                li {
                                    span.project-tile aria-hidden="true" { (shell::icon(icon)) }
                                    div { strong { (title) } p { (text) } }
                                }
                            }
                        }
                    }
                    footer { button.btn type="button" data-action="close-dialog" { "Done" } }
                }))
            }
        }
    }
}

fn summary(data: &PageData) -> Markup {
    let tests = data.definitions.len();
    let failing = verdicts(data)
        .iter()
        .filter(|(_, s)| *s == State::Failed)
        .count();
    let last = data.runs.iter().filter_map(|run| run.finished).max();
    html! {
        @if tests == 0 && data.runs.is_empty() {
            "Commands that check a card's work, and when they run"
        } @else {
            (listing::count(tests, "test", "tests"))
            @if let Some(last) = last { " \u{b7} last result " (when_tag(last)) }
            @if failing > 0 { ", " span.val-failing { (failing) " failing" } }
        }
        @if !data.manage { " \u{b7} only the owner can change them" }
    }
}

fn tab(data: &PageData, tab: Tab, id: &str, words: &str, count: &str) -> Markup {
    let on = data.tab == tab;
    html! {
        button type="button" role="tab" id={ "tab-" (id) } aria-controls={ "panel-" (id) }
            aria-selected=(on.to_string()) tabindex=(if on { "0" } else { "-1" }) {
            (words)
            @if count != "0" { " " span.badge data-variant="secondary" { (count) } }
        }
    }
}

fn panel(data: &PageData, tab: Tab, id: &str, inner: Markup) -> Markup {
    html! {
        div role="tabpanel" id={ "panel-" (id) } aria-labelledby={ "tab-" (id) } tabindex="-1"
            hidden[data.tab != tab] { (inner) }
    }
}

pub fn page(data: &PageData) -> Markup {
    let title = format!("Validation of {}", data.project.key);
    let mut frame = Frame::new(&title, "validation");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    let listed = data.runs.len();
    let full = i64::try_from(listed).is_ok_and(|n| n >= MAX_LISTED);
    let results = format!("{listed}{}", if full { "+" } else { "" });
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page.cards-page #list-page {
                (listing::head("Validation", Some(summary(data)), html! {
                    (open_button("val-how", "ghost", false, listing::ICON_INFO, "How it works"))
                    a.btn data-variant="ghost" href={ "/p/" (data.project.key) "/workflows" } {
                        (shell::icon(listing::ICON_FLOW)) "Workflows"
                    }
                    (open_button("check", "outline", false, listing::ICON_SEARCH, "Check a card"))
                    @if data.manage && !data.definitions.is_empty() {
                        (open_button("run-now", "outline", false, listing::ICON_PLAY, "Run now"))
                    }
                }))
                (flash(data.notice, data.error.as_deref()))
                div.tabs {
                    nav role="tablist" aria-orientation="horizontal" data-variant="line" aria-label="Validation" {
                        (tab(data, Tab::Tests, "tests", "Tests", &data.definitions.len().to_string()))
                        (tab(data, Tab::Results, "results", "Results", &results))
                    }
                    (panel(data, Tab::Tests, "tests", tests_panel(data)))
                    (panel(data, Tab::Results, "results", results_panel(data)))
                }
                (how_dialog())
                (check_dialog(data))
                @if data.manage {
                    (new_definition_dialog(data))
                    @for def in &data.definitions { (definition_dialog(data, def)) }
                    (run_now_dialog(data))
                }
            }
        },
    )
}

pub fn run_page(data: &RunData) -> Markup {
    let key = &data.project.key;
    let run = &data.run;
    let title = format!("Validation run {} of {key}", run.id);
    let mut frame = Frame::new(&title, "validation");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    let output = run.output.as_deref().unwrap_or_default();
    let limit = limit_text(run.definition.timeout_seconds);
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page.cards-page {
                a.wf-back href={ "/p/" (key) "/validation/runs" } { (shell::icon(ICON_BACK)) "Results" }
                div.page-head {
                    div.page-title {
                        h1.val-title { (run.definition.name) " " (state_badge(run.state)) }
                        p.meta {
                            (run_meta(key, run, &data.title)) " \u{b7} "
                            (when_tag(run.finished.unwrap_or(run.created)))
                        }
                    }
                    div.page-tools {
                        @if data.manage {
                            (again(key, run, html! {
                                button.btn data-variant="outline" type="submit" {
                                    (shell::icon(listing::ICON_ROTATE)) "Run again"
                                }
                            }))
                        }
                    }
                }
                div.val-stack {
                    section.card.dash-card aria-label="Facts" {
                        section {
                            dl.val-facts {
                                div {
                                    dt { "Took" }
                                    dd {
                                        @if let Some(ms) = run.duration_ms {
                                            (took_text(ms)) " of " (limit)
                                        } @else { "\u{2013}" }
                                    }
                                }
                                div {
                                    dt { "Exit code" }
                                    dd { @if let Some(code) = run.exit_code { (code) } @else { "\u{2013}" } }
                                }
                                div { dt { "Started by" } dd { (trigger_words(run)) } }
                                div {
                                    @if run.covered.is_empty() {
                                        dt { "Folder" }
                                        dd {
                                            @if run.definition.dir.is_empty() { "Repository root" }
                                            @else { span.mono { (run.definition.dir) } }
                                        }
                                    } @else {
                                        dt { "Covers" }
                                        dd {
                                            @for number in &run.covered {
                                                a href={ "/p/" (key) "/" (number) } { (key) "-" (number) } " "
                                            }
                                        }
                                    }
                                }
                            }
                            @if let Some(note) = &run.note { p.val-note { (note) } }
                            div.val-cmdline {
                                (shell::icon(listing::ICON_TERMINAL))
                                code #val-command tabindex="0" { (run.definition.command.join(" ")) }
                                button.btn data-variant="ghost" data-size="sm" type="button"
                                    data-action="copy-text" data-copy="val-command" aria-label="Copy the command" {
                                    (shell::icon(listing::ICON_COPY)) span data-copy-label { "Copy" }
                                }
                            }
                        }
                    }
                    section.card.dash-card aria-labelledby="output-heading" {
                        (card_head("output-heading", "Output", html! {
                            @if run.output_cut { p.hint { "Only the end was kept" } }
                            @if !output.is_empty() {
                                button.btn data-variant="ghost" data-size="sm" type="button"
                                    data-action="copy-text" data-copy="val-output" {
                                    (shell::icon(listing::ICON_COPY)) span data-copy-label { "Copy" }
                                }
                            }
                        }))
                        section {
                            @if output.is_empty() {
                                (quiet(listing::ICON_LOG, html! {
                                    @if matches!(run.state, State::Queued | State::Running) {
                                        "The output shows here when the run ends."
                                    } @else { "The command wrote nothing." }
                                }))
                            } @else {
                                // Focusable, so it can be scrolled with the keyboard.
                                pre.val-output #val-output tabindex="0" aria-labelledby="output-heading" { (output) }
                            }
                        }
                    }
                }
            }
        },
    )
}
