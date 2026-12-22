//! Markup of the validation pages (see `validation.rs`). Names, commands and
//! output are untrusted text; maud escapes them. Editing opens in `details`
//! elements, so the pages work by keyboard and without the script.

use aurora_store::test_definitions::TestDefinition;
use aurora_store::validation_policy::{Level, Mode, Rule, Source, TRIGGERS, Trigger};
use aurora_store::validation_runs::{State, ValidationRun};
use maud::{Markup, html};

use super::contexts::fresh_request_id;
use super::forms::{empty_box, flash, label_text};
use super::listing;
use super::time::{ago, utc_iso, utc_text};
use super::validation::{Fields, PolicyData, RunData, RunsData};
use super::view::{Frame, layout};

fn trigger_name(trigger: Trigger) -> &'static str {
    match trigger {
        Trigger::Revision => "New revision",
        Trigger::TaskCompletion => "Task completion",
        Trigger::InitiativeCompletion => "Initiative completion",
        Trigger::Manual => "By hand",
    }
}

fn tabs(key: &str, results: bool) -> Markup {
    html! {
        nav.validation-tabs aria-label="Validation" {
            a.btn href={ "/p/" (key) "/validation" }
                data-variant=(if results { "ghost" } else { "secondary" })
                aria-current=[(!results).then_some("page")] { "Definitions and policy" }
            a.btn href={ "/p/" (key) "/validation/runs" }
                data-variant=(if results { "secondary" } else { "ghost" })
                aria-current=[results.then_some("page")] { "Results" }
        }
    }
}

fn request_id() -> Markup {
    html! { input type="hidden" name="request_id" value=(fresh_request_id()); }
}

/// The refused fields, when they belong to the form `id`.
fn drafted<'a>(draft: &'a Fields, id: &str) -> Option<&'a Fields> {
    (draft.get("form") == Some(id)).then_some(draft)
}

fn lines_of<'a>(items: impl Iterator<Item = &'a String>) -> String {
    items.map(String::as_str).collect::<Vec<_>>().join("\n")
}

/// Whether the line-per-item form can hold the definition without changing it.
fn editable_here(def: &TestDefinition) -> bool {
    let broken = |text: &String| text.contains(['\n', '\r']);
    !def.command.iter().any(broken)
        && !def.env.values().any(broken)
        && def.command.last().is_some_and(|last| !last.is_empty())
}

fn area_text(id: &str, name: &str, label: &str, value: &str, rows: u8, hint: &str) -> Markup {
    html! {
        div.field {
            label.label for=(id) { (label) }
            textarea.textarea.mono id=(id) name=(name) rows=(rows) spellcheck="false"
                aria-describedby={ (id) "-hint" } {
                // A parser drops the first line break of a textarea.
                @if value.starts_with('\n') { "\n" }
                (value)
            }
            p.hint id={ (id) "-hint" } { (hint) }
        }
    }
}

fn definition_form(
    data: &PolicyData,
    id: &str,
    action: &str,
    def: Option<&TestDefinition>,
    button: &str,
) -> Markup {
    let draft = drafted(&data.draft, id);
    let value = |name: &str, stored: String| {
        draft
            .and_then(|d| d.get(name))
            .map_or(stored, str::to_string)
    };
    let name = value("name", def.map(|d| d.name.clone()).unwrap_or_default());
    let command = value(
        "command",
        def.map(|d| lines_of(d.command.iter())).unwrap_or_default(),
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
    let timeout = value(
        "timeout",
        def.map(|d| d.timeout_seconds.to_string())
            .unwrap_or_default(),
    );
    let cost = value(
        "cost",
        def.map_or("normal", |d| d.cost_class.as_str()).to_string(),
    );
    let areas = value(
        "areas",
        def.map(|d| lines_of(d.areas.iter())).unwrap_or_default(),
    );
    html! {
        form.settings-form method="post" action=(action) data-busy="Saving\u{2026}" {
            (request_id())
            input type="hidden" name="form" value=(id);
            div.field {
                label.label for={ (id) "-name" } { (label_text("Name", true)) }
                input.input id={ (id) "-name" } name="name" value=(name) required maxlength="100"
                    autocomplete="off";
            }
            (area_text(&format!("{id}-command"), "command", "Command (required)", &command, 3,
                "The program on the first line, then one argument per line. No shell is used."))
            div.field {
                label.label for={ (id) "-dir" } { (label_text("Working folder", false)) }
                input.input.mono id={ (id) "-dir" } name="dir" value=(dir) maxlength="1000"
                    spellcheck="false" autocomplete="off" placeholder="Repository root";
            }
            (area_text(&format!("{id}-env"), "env", "Environment (optional)", &env, 2,
                "One NAME=value per line. Everyone who can read the project sees these."))
            div.field {
                label.label for={ (id) "-timeout" } { "Time limit in seconds" }
                input.input id={ (id) "-timeout" } name="timeout" value=(timeout) inputmode="numeric"
                    autocomplete="off" placeholder="600";
            }
            div.field {
                label.label for={ (id) "-cost" } { "Cost" }
                select.select id={ (id) "-cost" } name="cost" {
                    @for class in ["cheap", "normal", "expensive"] {
                        option value=(class) selected[cost == class] { (class) }
                    }
                }
            }
            (area_text(&format!("{id}-areas"), "areas", "Areas (optional)", &areas, 2,
                "Paths or @names, one per line."))
            div.row.settings-actions { button.btn type="submit" { (button) } }
        }
    }
}

fn definition_item(data: &PolicyData, def: &TestDefinition) -> Markup {
    let key = &data.project.key;
    let id = format!("definition-{}", def.id);
    let base = format!("/p/{key}/validation/definitions/{}", def.id);
    let remove = format!("{id}-remove");
    html! {
        li.validation-card data-definition=(def.name) {
            h3 { (def.name) " " span.badge data-variant="outline" { (def.cost_class.as_str()) } }
            p.mono.validation-command { (def.command.join(" ")) }
            p.hint {
                "Time limit " (def.timeout_seconds) " s"
                @if !def.dir.is_empty() { ", in " (def.dir) }
                @if !def.areas.is_empty() { ", areas " (def.areas.join(", ")) }
            }
            @if data.manage {
                details open[drafted(&data.draft, &id).is_some()] {
                    summary { "Edit " (def.name) }
                    @if editable_here(def) {
                        (definition_form(data, &id, &format!("{base}/save"), Some(def), "Save definition"))
                    } @else {
                        p.hint {
                            "This definition has line breaks or an empty last argument; "
                            "edit it through the API."
                        }
                    }
                    form method="post" action={ (base) "/remove" } data-busy="Removing\u{2026}" {
                        (request_id())
                        input type="hidden" name="form" value=(remove);
                        button.btn type="submit" data-variant="destructive" { "Remove " (def.name) }
                    }
                }
            }
        }
    }
}

/// Where a rule lives.
#[derive(Clone, Copy)]
enum Scope<'a> {
    Project,
    Area(&'a str),
    /// A new area, named in the form.
    NewArea,
    Task(i64),
}

fn rule_form(
    data: &PolicyData,
    id: &str,
    scope: Scope<'_>,
    existing: Option<(usize, &Rule)>,
) -> Markup {
    let key = &data.project.key;
    let draft = drafted(&data.draft, id);
    let rule = existing.map(|(_, rule)| rule);
    let chosen = |name: &str, stored: &str| {
        draft
            .and_then(|d| d.get(name))
            .map_or_else(|| stored.to_string(), str::to_string)
    };
    let trigger = chosen("trigger", rule.map_or("revision", |r| r.trigger.as_str()));
    let mode = chosen(
        "mode",
        if rule.is_some_and(|r| r.mode == Mode::Replace) {
            "replace"
        } else {
            "add"
        },
    );
    let postpone = chosen(
        "postpone_to",
        rule.and_then(|r| r.postpone_to).map_or("", Trigger::as_str),
    );
    let ticked = |name: &str| match draft {
        Some(d) => d.all("definition").any(|n| n == name),
        None => rule.is_some_and(|r| r.definitions.iter().any(|n| n == name)),
    };
    html! {
        form.settings-form method="post" action={ "/p/" (key) "/validation/rules" } data-busy="Saving\u{2026}" {
            (request_id())
            input type="hidden" name="form" value=(id);
            @match scope {
                Scope::Area(area) => { input type="hidden" name="area" value=(area); }
                Scope::Task(number) => { input type="hidden" name="task" value=(number); }
                Scope::NewArea => {
                    div.field {
                        label.label for={ (id) "-area" } { (label_text("Area", true)) }
                        input.input.mono id={ (id) "-area" } name="area" required
                            value=(chosen("area", "")) placeholder="src/ui or @name"
                            spellcheck="false" autocomplete="off";
                    }
                }
                Scope::Project => {}
            }
            @if let Some((index, rule)) = existing {
                input type="hidden" name="index" value=(index);
                input type="hidden" name="expected"
                    value=(serde_json::to_string(rule).unwrap_or_default());
            }
            div.field {
                label.label for={ (id) "-trigger" } { "Trigger" }
                select.select id={ (id) "-trigger" } name="trigger" {
                    @for t in TRIGGERS {
                        option value=(t.as_str()) selected[trigger == t.as_str()] { (trigger_name(t)) }
                    }
                }
            }
            div.field {
                label.label for={ (id) "-mode" } { "Inherited rules" }
                select.select id={ (id) "-mode" } name="mode" {
                    option value="add" selected[mode == "add"] { "Add to them" }
                    option value="replace" selected[mode == "replace"] { "Replace them for this trigger" }
                }
            }
            fieldset.validation-checks {
                legend { "Test definitions" }
                @for def in &data.definitions {
                    label {
                        input type="checkbox" name="definition" value=(def.name) checked[ticked(&def.name)];
                        " " (def.name)
                    }
                }
            }
            div.field {
                label.label for={ (id) "-postpone" } { "Postpone to" }
                select.select id={ (id) "-postpone" } name="postpone_to" {
                    option value="" selected[postpone.is_empty()] { "Do not postpone" }
                    @for t in [Trigger::TaskCompletion, Trigger::InitiativeCompletion] {
                        option value=(t.as_str()) selected[postpone == t.as_str()] { (trigger_name(t)) }
                    }
                }
            }
            div.row.settings-actions {
                button.btn type="submit" name="action" value="save" {
                    @if existing.is_some() { "Save rule" } @else { "Add rule" }
                }
                @if existing.is_some() {
                    button.btn type="submit" name="action" value="remove" data-variant="destructive" {
                        "Remove rule"
                    }
                }
            }
        }
    }
}

fn rule_text(rule: &Rule) -> String {
    let what = if rule.definitions.is_empty() {
        "nothing".to_string()
    } else {
        rule.definitions.join(", ")
    };
    let mode = if rule.mode == Mode::Replace {
        " only"
    } else {
        ""
    };
    let later = rule
        .postpone_to
        .map(|to| format!(", postponed to {}", trigger_name(to).to_lowercase()))
        .unwrap_or_default();
    format!("{}: {what}{mode}{later}", trigger_name(rule.trigger))
}

/// The rules of one scope, each editable, and a form for one more.
fn rule_list(data: &PolicyData, prefix: &str, scope: Scope<'_>, rules: &[Rule]) -> Markup {
    let add = format!("{prefix}-new");
    html! {
        @if rules.is_empty() {
            p.hint { "No rules." }
        }
        ol.validation-rules {
            @for (index, rule) in rules.iter().enumerate() {
                @let id = format!("{prefix}-{index}");
                li {
                    @if data.manage {
                        details open[drafted(&data.draft, &id).is_some()] {
                            summary { (rule_text(rule)) }
                            (rule_form(data, &id, scope, Some((index, rule))))
                        }
                    } @else {
                        (rule_text(rule))
                    }
                }
            }
        }
        @if data.manage {
            details open[drafted(&data.draft, &add).is_some()] {
                summary { "Add a rule" }
                (rule_form(data, &add, scope, None))
            }
        }
    }
}

fn source_text(from: &Source) -> String {
    let scope = match from.level {
        Level::Project => "project".to_string(),
        Level::Area => format!("area {}", from.area.as_deref().unwrap_or_default()),
        Level::Task => "task".to_string(),
    };
    format!("{scope} rule {}", from.rule)
}

fn effective(data: &PolicyData) -> Markup {
    let key = &data.project.key;
    let of = if let Some(task) = &data.task {
        format!("Task {key}-{}", task.number)
    } else if !data.effective.areas.is_empty() {
        format!("Area {}", data.effective.areas.join(", "))
    } else {
        "Work with no declared area".to_string()
    };
    html! {
        section.settings-group aria-labelledby="effective-heading" {
            h2 #effective-heading { "Effective policy" }
            form.settings-form method="get" action={ "/p/" (key) "/validation" } {
                div.field {
                    label.label for="effective-task" { "Task number" }
                    input.input #effective-task name="task" value=(data.asked_task) inputmode="numeric"
                        autocomplete="off";
                }
                div.field {
                    label.label for="effective-area" { "Or an area" }
                    input.input.mono #effective-area name="area" value=(data.asked_area)
                        spellcheck="false" autocomplete="off";
                }
                div.row.settings-actions { button.btn type="submit" data-variant="outline" { "Show" } }
            }
            @if let Some(error) = &data.lookup_error {
                p.field-msg role="alert" { (error) }
            }
            h3 { (of) }
            dl.validation-effective {
                @for policy in &data.effective.triggers {
                    dt { (trigger_name(policy.trigger)) }
                    dd {
                        @if policy.run.is_empty() && policy.postponed.is_empty() {
                            "Nothing"
                        }
                        @for due in &policy.run {
                            div {
                                strong { (due.definition) }
                                " from " (source_text(&due.from))
                                @if let Some(from) = due.postponed_from {
                                    ", postponed from " (trigger_name(from).to_lowercase())
                                }
                            }
                        }
                        @for later in &policy.postponed {
                            div {
                                (later.definition) " waits for " (trigger_name(later.to).to_lowercase())
                                " (" (source_text(&later.from)) ")"
                            }
                        }
                    }
                }
            }
            @if let Some(task) = &data.task {
                h3 { "Rules of this task" }
                (rule_list(data, "task", Scope::Task(task.number), &task.rules))
            }
        }
    }
}

pub fn policy_page(data: &PolicyData) -> Markup {
    let key = &data.project.key;
    let title = format!("Validation of {key}");
    let mut frame = Frame::new(&title, "validation");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page.validation-page {
                (listing::head("Validation", Some(html! { "Commands that check work, and when they run." }), html! {}))
                (tabs(key, false))
                (flash(data.notice, data.error.as_deref()))
                @if !data.manage {
                    p.hint { "Only the owner can change definitions and rules." }
                }
                section.settings-group aria-labelledby="definitions-heading" {
                    h2 #definitions-heading { "Test definitions" }
                    @if data.definitions.is_empty() {
                        (empty_box(html! { "No test definitions yet." }))
                    } @else {
                        ul.validation-list {
                            @for def in &data.definitions { (definition_item(data, def)) }
                        }
                    }
                    @if data.manage {
                        details open[drafted(&data.draft, "definition-new").is_some()] {
                            summary { "Add a test definition" }
                            (definition_form(data, "definition-new",
                                &format!("/p/{key}/validation/definitions"), None, "Add definition"))
                        }
                    }
                }
                section.settings-group aria-labelledby="rules-heading" {
                    h2 #rules-heading { "Policy rules" }
                    h3 { "Whole project" }
                    (rule_list(data, "project", Scope::Project, &data.policy.project))
                    @for (at, scope) in data.policy.areas.iter().enumerate() {
                        h3 { "Area " (scope.area) }
                        (rule_list(data, &format!("area{at}"), Scope::Area(&scope.area), &scope.rules))
                    }
                    @if data.manage {
                        details open[drafted(&data.draft, "new-area").is_some()] {
                            summary { "Add a rule for another area" }
                            (rule_form(data, "new-area", Scope::NewArea, None))
                        }
                    }
                }
                (effective(data))
            }
        },
    )
}

fn state_badge(state: State) -> Markup {
    let variant = match state {
        State::Passed => "secondary",
        State::Queued | State::Running => "outline",
        State::Failed | State::Inconclusive => "destructive",
    };
    html! { span.badge data-variant=(variant) { (state.as_str()) } }
}

fn duration(ms: Option<i64>) -> String {
    ms.map_or_else(
        || "no duration yet".to_string(),
        |ms| format!("{:.1} s", ms as f64 / 1000.0),
    )
}

/// State, task, revision, time and duration of a run.
fn run_facts(key: &str, run: &ValidationRun, now: i64) -> Markup {
    let short: String = run.revision.chars().take(12).collect();
    html! {
        p.hint {
            a href={ "/p/" (key) "/" (run.number) } { (key) "-" (run.number) }
            " · revision " code title=(run.revision) { (short) }
            " · " (duration(run.duration_ms))
            " · queued " time datetime=(utc_iso(run.created)) title=(utc_text(run.created)) {
                (ago(now, run.created))
            }
            @if let Some(code) = run.exit_code { " · exit code " (code) }
        }
        @if let Some(note) = &run.note { p.validation-note { (note) } }
    }
}

fn again(key: &str, run: &ValidationRun) -> Markup {
    html! {
        form method="post" action={ "/p/" (key) "/validation/run" } data-busy="Queuing\u{2026}" {
            (request_id())
            input type="hidden" name="definition" value=(run.definition.id);
            input type="hidden" name="revision_id" value=(run.revision_id);
            button.btn type="submit" data-variant="outline" { "Run " (run.definition.name) " again" }
        }
    }
}

pub fn runs_page(data: &RunsData) -> Markup {
    let key = &data.project.key;
    let title = format!("Validation results of {key}");
    let mut frame = Frame::new(&title, "validation");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    let chosen = data.draft.get("definition").unwrap_or_default();
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page.validation-page {
                (listing::head("Validation", Some(html! { "Recent runs, newest first." }), html! {}))
                (tabs(key, true))
                (flash(data.notice, data.error.as_deref()))
                @if data.manage {
                    section.settings-group aria-labelledby="run-now-heading" {
                        h2 #run-now-heading { "Run now" }
                        form.settings-form method="post" action={ "/p/" (key) "/validation/run" }
                            data-busy="Queuing\u{2026}" {
                            (request_id())
                            div.field {
                                label.label for="run-task" { (label_text("Task number", true)) }
                                input.input #run-task name="number" required inputmode="numeric"
                                    autocomplete="off" value=(data.draft.get("number").unwrap_or_default());
                            }
                            div.field {
                                label.label for="run-definition" { "What to run" }
                                select.select #run-definition name="definition" {
                                    option value="manual" { "Everything the policy lists by hand" }
                                    @for def in &data.definitions {
                                        option value=(def.id) selected[chosen == def.id.to_string()] { (def.name) }
                                    }
                                }
                                p.hint { "Runs on the task's newest revision." }
                            }
                            div.row.settings-actions { button.btn type="submit" { "Run now" } }
                        }
                    }
                }
                section.settings-group aria-labelledby="runs-heading" {
                    h2 #runs-heading { "Recent runs" }
                    @if data.runs.is_empty() {
                        (empty_box(html! { "Nothing has run yet." }))
                    } @else {
                        ul.validation-list {
                            @for run in &data.runs {
                                li.validation-card data-run=(run.id) data-state=(run.state.as_str()) {
                                    h3 { (run.definition.name) " " (state_badge(run.state)) }
                                    (run_facts(key, run, data.now))
                                    div.row {
                                        a.btn data-variant="ghost" href={ "/p/" (key) "/validation/runs/" (run.id) } {
                                            "Output of run " (run.id)
                                        }
                                        @if data.manage { (again(key, run)) }
                                    }
                                }
                            }
                        }
                    }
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
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page.validation-page {
                (listing::head("Validation", Some(html! { "Run " (run.id) }), html! {}))
                (tabs(key, true))
                h2 { (run.definition.name) " " (state_badge(run.state)) }
                (run_facts(key, run, data.now))
                p.mono.validation-command { (run.definition.command.join(" ")) }
                @if data.manage { (again(key, run)) }
                h3 #output-heading { "Output" }
                @if run.output_cut { p.hint { "Only the end of the output was kept." } }
                @if output.is_empty() {
                    p.hint { "No output." }
                } @else {
                    // Focusable, so it can be scrolled with the keyboard.
                    pre.validation-output tabindex="0" aria-labelledby="output-heading" { (output) }
                }
            }
        },
    )
}
