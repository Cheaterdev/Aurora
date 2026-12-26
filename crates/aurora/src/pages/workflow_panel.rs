//! The side panel of the workflow editor: the fields of the step, trigger, link
//! or action picked on the drawing.
//!
//! What the drawing cannot say comes first. Every other setting is one line with
//! its value, opened to change it; the rare ones (`wf-rare`) are opened from the
//! panel's menu and are lines like the others without the script. All fields are
//! in the form at any time, opened or not.

use aurora_store::initiatives::COMPLETED_KIND;
use maud::{Markup, html};
use serde_json::Value;

use super::listing;
use super::project_settings_view::ICON_CHEVRON;
use super::shell;
use super::workflow_canvas::{
    action_icon, action_words, capital, condition_of, is_block, items, role_hue, role_icon, text,
    trigger_words,
};
use super::workflow_condition as cond;
use super::workflow_editor::EditorData;
use super::workflow_editor_view::{
    ICON_ARROW, default_wait, dropdown, field_error, field_id, input, nothing_to_pick, problem_box,
    problems_of, right_words, rights, tests,
};
use super::workflow_fields::{Field, Group, Kind, hint, link_group, node_group, path_of, shown};

const ICON_UP: &str = "M12 19V5 M6 11l6-6 6 6";
const ICON_DOWN: &str = "M12 5v14 M6 13l6 6 6-6";
const ICON_CHANGE: &str = "M4 8h14l-4-4 M20 16H6l4 4";

fn find<'a>(group: &'a Group, suffix: &str) -> Option<&'a Field> {
    group.fields.iter().find(|f| {
        f.name
            .split_once('.')
            .and_then(|(_, rest)| rest.split_once('.'))
            .is_some_and(|(_, own)| own == suffix)
    })
}

fn tile(node: Option<&Value>) -> Markup {
    match node {
        Some(node) => listing::tile(role_hue(text(node, "role")), role_icon(node)),
        None => {
            html! { span.project-tile.wf-zap-tile aria-hidden="true" { (shell::icon(listing::ICON_ZAP)) } }
        }
    }
}

/// A menu item that opens the line `slug` of the panel.
fn opens(slug: &str, icon: &str, label: &str) -> Markup {
    html! {
        button role="menuitem" type="button" data-wf-open=(slug) { (shell::icon(icon)) (label) }
    }
}

fn op_items(group: &Group, which: &str) -> Markup {
    html! {
        @for (op, label) in group.ops.iter().filter(|(op, _)| op.starts_with(which)) {
            button role="menuitem" type="submit" name="op" value=(op)
                class=[(which == "delete").then_some("wf-delete")] {
                (shell::icon(match which {
                    "delete" => listing::ICON_TRASH,
                    _ if op.starts_with("node-earlier") => ICON_UP,
                    _ => ICON_DOWN,
                }))
                (label)
            }
        }
    }
}

struct Head<'a> {
    label: String,
    art: Markup,
    title: &'a str,
    sub: &'a str,
    /// What is done to the whole item.
    menu: Markup,
}

/// The panel around `body`.
fn panel(data: &EditorData, group: &Group, head: Head<'_>, body: &Markup) -> Markup {
    let Head {
        label,
        art,
        title,
        sub,
        menu,
    } = head;
    // The others are said at their fields.
    let unplaced: Vec<_> = problems_of(data, &group.id)
        .into_iter()
        .filter(|problem| {
            !group.fields.iter().any(|field| {
                path_of(&field.name) == problem.path
                    && body
                        .0
                        .contains(&format!("id=\"{}-error\"", field_id(field)))
            })
        })
        .collect();
    html! {
        section.card.wf-panel id=(group.id) data-title=(group.title) aria-label=(label) {
            header.wf-panel-head {
                (art)
                div.wf-grow {
                    div.wf-panel-name {
                        h2 tabindex="-1" { (title) }
                        @if group.id.starts_with("wf-node-") {
                            button.btn data-variant="ghost" data-size="icon-xs" type="button"
                                data-wf-open="name" aria-label="Change name and role" {
                                (shell::icon(listing::ICON_EDIT))
                            }
                        }
                    }
                    @if !sub.is_empty() { p.meta { (sub) } }
                }
                (dropdown(&format!("{}-menu", group.id), html! {
                    (shell::icon(listing::ICON_MORE))
                    span.sr-only { (group.title) ": more" }
                }, "ghost", Some("icon-sm"), "end", html! {
                    (menu)
                    hr role="separator";
                    (op_items(group, "delete"))
                }))
                button.btn data-variant="ghost" data-size="icon-sm" type="button" data-wf-close
                    aria-label={ "Close " (group.title) } { (shell::icon(listing::ICON_CLOSE)) }
            }
            div.wf-panel-body {
                @if !unplaced.is_empty() { (problem_box(&unplaced)) }
                (body)
            }
        }
    }
}

/// A field with its label above.
fn stacked(data: &EditorData, field: &Field, label: &str) -> Markup {
    html! {
        div.wf-field.wf-col {
            @if let Some(missing) = nothing_to_pick(data, field) {
                span.label { (label) }
                (missing)
            } @else {
                label.label for=(field_id(field)) { (label) }
                (input(data, field))
                @if let Some(help) = hint(&field.name) { p.hint { (help) } }
            }
            (field_error(data, field))
        }
    }
}

/// The only field of a line, which already names it.
fn alone(data: &EditorData, field: &Field, unit: &str) -> Markup {
    html! {
        div.wf-field.wf-col {
            label.sr-only for=(field_id(field)) { (field.label) }
            @if unit.is_empty() { (input(data, field)) } @else {
                span.wf-unit { (input(data, field)) span.meta { (unit) } }
            }
            (field_error(data, field))
        }
    }
}

/// A setting as a line: its name and `value`, and `inner` to change it. `set`
/// marks a value that is not the usual one.
fn line(slug: &str, name: &str, value: &str, set: bool, inner: &Markup) -> Markup {
    folded(slug, name, value, set, false, inner)
}

fn rare(slug: &str, name: &str, value: &str, inner: &Markup) -> Markup {
    folded(slug, name, value, true, true, inner)
}

fn folded(slug: &str, name: &str, value: &str, set: bool, rare: bool, inner: &Markup) -> Markup {
    let wrong = inner.0.contains("class=\"field-error\"");
    html! {
        details.wf-row.wf-rare[rare] data-row=(slug) open[wrong] {
            summary {
                b { (name) }
                span.wf-row-value data-set[set] { (value) }
                (shell::icon(ICON_CHEVRON))
            }
            div.wf-row-body { (inner) }
        }
    }
}

/// A switch as a line of its own.
fn flag(data: &EditorData, field: &Field, name: &str) -> Markup {
    html! {
        div.wf-row {
            label.wf-row-switch for=(field_id(field)) { b { (name) } (input(data, field)) }
            @if let Some(help) = hint(&field.name) { p.hint { (help) } }
            (field_error(data, field))
        }
    }
}

fn entries(value: &str) -> usize {
    value.split(',').filter(|w| !w.trim().is_empty()).count()
}

fn seconds_words(seconds: i64) -> String {
    let of = |n: i64, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
    match seconds {
        0 => "No wait".into(),
        s if s % 3600 == 0 => of(s / 3600, "hour"),
        s if s % 60 == 0 => of(s / 60, "minute"),
        s => of(s, "second"),
    }
}

pub fn node_panel(data: &EditorData, i: usize, node: &Value) -> Markup {
    let group = node_group(i, node, &data.choices);
    let of = |name: &str| find(&group, name);
    let value = |name: &str| of(name).map_or_else(String::new, |f| shown(&data.base, f));
    let (key, role) = (text(node, "key"), text(node, "role"));

    let allowed: Vec<String> = value("rights")
        .split(',')
        .map(|w| right_words(w.trim()).to_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    let allowed = if allowed.is_empty() {
        "Nothing".to_string()
    } else {
        capital(&allowed.join(", "))
    };
    let scope: Vec<String> = [
        ("scope.projects", "project", "projects"),
        ("scope.labels", "label", "labels"),
        ("scope.cards", "card", "cards"),
    ]
    .iter()
    .map(|(name, one, many)| (entries(&value(name)), one, many))
    .filter(|(n, _, _)| *n > 0)
    .map(|(n, one, many)| listing::count(n, one, many))
    .collect();
    let mode = value("batch.mode");
    let batched = !matches!(mode.as_str(), "" | "none");
    let batch = match mode.as_str() {
        "" | "none" => "One".to_string(),
        "count" if value("batch.count").is_empty() => "After a number of cards".to_string(),
        "count" => format!("After {} cards", value("batch.count")),
        "window" => match value("batch.window_seconds").parse() {
            Ok(seconds) => format!("After {}", seconds_words(seconds)),
            Err(_) => "After a wait".to_string(),
        },
        other => other.to_string(),
    };
    let context = value("context");

    let menu = html! {
        (opens("name", listing::ICON_EDIT, "Name and role"))
        (op_items(&group, "node-"))
    };
    let body = html! {
        @if let Some(field) = of("agent") { (stacked(data, field, field.label)) }
        @if let Some(field) = of("message") { (stacked(data, field, field.label)) }
        div.wf-rows {
            (rare("name", "Name and role", key, &html! {
                @for name in ["key", "role"] {
                    @if let Some(field) = of(name) { (stacked(data, field, field.label)) }
                }
            }))
            @if let Some(field) = of("rights") {
                (line("rights", field.label, &allowed, true, &rights(data, field)))
            }
            (line("scope", "Works on",
                &if scope.is_empty() { "Every card".to_string() } else { scope.join(", ") },
                !scope.is_empty(), &html! {
                    @for (name, label) in [
                        ("scope.projects", "Project keys"),
                        ("scope.labels", "Label ids"),
                        ("scope.cards", "Card numbers"),
                    ] {
                        @if let Some(field) = of(name) { (stacked(data, field, label)) }
                    }
                }))
            (line("batch", "Cards at a time", &batch, batched, &html! {
                @for (name, label) in [
                    ("batch.mode", "A run takes"),
                    ("batch.count", "Cards that start it"),
                    ("batch.window_seconds", "Seconds to wait"),
                    ("batch.cap", "Most cards in one run"),
                    ("batch.failed_link", "Link for cards that fail"),
                ] {
                    // The others count only for their mode; one still set stays,
                    // so that it can be cleared.
                    @let used = match name {
                        "batch.mode" => true,
                        "batch.count" => mode == "count",
                        "batch.window_seconds" => mode == "window",
                        _ => batched,
                    };
                    @if let Some(field) = of(name).filter(|_| used || !value(name).is_empty()) {
                        (stacked(data, field, label))
                    }
                }
            }))
            // A card's team decides where it works, so a context is offered only
            // to a step that already names one, to be cleared.
            @if !context.is_empty() {
                (line("context", "Context", &context, true, &html! {
                    @if let Some(field) = of("context") { (alone(data, field, "")) }
                    @if let Some(field) = of("create_context") {
                        label.label.wf-switch-line { (input(data, field)) (field.label) }
                        (field_error(data, field))
                    }
                }))
            }
            @if let Some(field) = of("validator") { (flag(data, field, field.label)) }
        }
    };
    let head = Head {
        label: format!("Step {key}"),
        art: tile(Some(node)),
        title: key,
        sub: role,
        menu,
    };
    panel(data, &group, head, &body)
}

/// The condition of a link: how its run must end when that can be asked, a
/// label for each other line, and its text when the form cannot hold it.
fn condition(data: &EditorData, field: &Field, link: &Value) -> Markup {
    let Some(form) = cond::form(link.get("condition")) else {
        let words = condition_of(link);
        return html! {
            div.wf-field.wf-col {
                span.label { (field.label) }
                span.wf-cond-words { (if words.is_empty() { "a condition".into() } else { words }) }
            }
            details.wf-cond-text data-row="cond-text" open[!problem_free(data, field)] {
                summary { "Edit as text" }
                (alone(data, field, ""))
            }
        };
    };
    let name = &field.name;
    let id = field_id(field);
    let from = text(link, "from");
    let ending = (!from.is_empty() && text(link, "on") == "run.finished")
        .then(|| cond::ending(&form))
        .flatten();
    let place = ending.and_then(|(place, _)| place);
    let labels = form.lines.len() - usize::from(place.is_some());
    html! {
        input type="hidden" name={ "cond:" (name) } value=(form.lines.len());
        @if let Some((_, had)) = ending {
            fieldset.wf-ending {
                legend.label { "When " (from) }
                div.wf-seg {
                    @for (value, words) in [("success", "Succeeds"), ("failed", "Fails"), ("", "Either")] {
                        label {
                            input type="radio" name={ (name) ":ending" } value=(value) checked[value == had];
                            span { (words) }
                        }
                    }
                }
            }
        }
        fieldset.wf-cond {
            legend.label { (field.label) }
            // Beside an ending, all lines count: that is not one of several.
            @if labels > 1 && place.is_none() {
                select.select #{ (id) "-mode" } name={ (name) ":mode" } aria-label="How the lines join" {
                    option value="all" selected[form.mode == "all"] { "All of these" }
                    option value="any" selected[form.mode == "any"] { "Any of these" }
                }
            } @else {
                input type="hidden" name={ (name) ":mode" } value=(form.mode);
            }
            // Numbered as shown: a changed ending moves the stored places.
            @for (at, (n, line)) in form.lines.iter().enumerate().filter(|(n, _)| Some(*n) != place).enumerate() {
                details.wf-cond-item data-row={ "cond-" (at) } {
                    summary.wf-cond-label { (line_words(data, line)) }
                    (condition_line(data, &format!("{name}:{n}"), &format!("{id}-{n}"), n + 1, line))
                }
            }
            @if form.lines.len() < cond::MAX_LINES {
                select.wf-cond-new #{ (id) "-new" } name={ (name) ":new" } aria-label="Add a condition" {
                    option value="" selected { "+ Condition" }
                    // Already capitalized, unlike the words of triggers and actions.
                    @for (value, words) in cond::FIELDS {
                        option value=(value) { (words) }
                    }
                }
            }
            (field_error(data, field))
        }
    }
}

fn problem_free(data: &EditorData, field: &Field) -> bool {
    field_error(data, field).0.is_empty()
}

/// A line of a condition as its label says it.
fn line_words(data: &EditorData, line: &cond::Line) -> String {
    let field = match cond::FIELDS.iter().find(|(field, _)| *field == line.field) {
        Some((cond::PAYLOAD, _)) if !line.name.is_empty() => line.name.as_str(),
        Some((cond::PAYLOAD, _)) => "Field of the event",
        Some((_, words)) => words,
        None => &line.field,
    };
    let op = cond::OPS
        .iter()
        .find(|(op, _)| *op == line.op)
        .map_or(line.op.as_str(), |(_, words)| words);
    let offered = cond::values(&line.field, &data.choices);
    let say = |value: &str| {
        offered
            .iter()
            .find(|(offer, _)| offer == value)
            .map_or_else(|| value.to_string(), |(_, words)| words.clone())
    };
    let value = if line.op == "in" {
        let words: Vec<String> = line.value.split(',').map(|v| say(v.trim())).collect();
        words.join(", ")
    } else {
        say(&line.value)
    };
    let value = if value.is_empty() { "\u{2026}" } else { &value };
    let not = if line.not { "Not: " } else { "" };
    format!("{not}{field} {op} {value}")
}

fn condition_line(
    data: &EditorData,
    name: &str,
    id: &str,
    number: usize,
    line: &cond::Line,
) -> Markup {
    let offered = cond::values(&line.field, &data.choices);
    let known = cond::FIELDS.iter().any(|(field, _)| *field == line.field);
    let label = |what: &str| format!("Condition {number}: {what}");
    html! {
        div.wf-cond-line {
            select.select #{ (id) "-field" } name={ (name) ":field" } aria-label=(label("field")) {
                option value="" { "Remove this line" }
                @for (value, words) in cond::FIELDS {
                    option value=(value) selected[value == line.field] { (words) }
                }
                @if !known { option value=(line.field) selected { (line.field) " (unknown)" } }
            }
            @if line.field == cond::PAYLOAD {
                input.input #{ (id) "-name" } type="text" name={ (name) ":name" } value=(line.name)
                    placeholder="name" aria-label=(label("name in the event"));
            }
            select.select #{ (id) "-op" } name={ (name) ":op" } aria-label=(label("comparison")) {
                @for (value, words) in cond::OPS {
                    option value=(value) selected[value == line.op] { (words) }
                }
            }
            @if line.op != "in" && !offered.is_empty() {
                select.select #{ (id) "-value" } name={ (name) ":value" } aria-label=(label("value")) {
                    @for (value, words) in &offered {
                        option value=(value) selected[*value == line.value] { (words) }
                    }
                    @if !offered.iter().any(|(value, _)| *value == line.value) {
                        option value=(line.value) selected { (line.value) }
                    }
                }
            } @else {
                input.input #{ (id) "-value" } type="text" name={ (name) ":value" } value=(line.value)
                    placeholder=(if line.op == "in" { "separated by commas" } else { "" })
                    aria-label=(label("value"));
            }
            div.wf-cond-foot {
                label.label {
                    input.input type="checkbox" name={ (name) ":not" } value="yes" checked[line.not]
                        aria-label=(label("not"));
                    "Not"
                }
                span.wf-grow {}
                button.btn data-variant="ghost" data-size="sm" type="button" data-wf-uncond { "Remove" }
                button.btn data-variant="outline" data-size="sm" type="button" data-wf-fold { "Done" }
            }
        }
    }
}

/// The fields of the action `kind` that are asked first.
fn wanted(kind: &str) -> &'static [&'static str] {
    match kind {
        "create_card" => &["action.title", "action.description", "action.column_id"],
        "comment" => &["action.text"],
        "move" => &["action.column_id"],
        "assign" => &["action.assignee_id"],
        "add_label" | "remove_label" => &["action.label_id"],
        "start_agent" => &["action.agent", "action.message"],
        "send_webhook" => &["action.webhook"],
        "run_test" => &["action.definition"],
        "refuse_move" => &["action.message"],
        "require_tests" => &["action.definitions"],
        _ => &[],
    }
}

/// The step a link follows; the project's events when it is none.
fn from_select(data: &EditorData, field: &Field, from: &str) -> Markup {
    html! {
        div.wf-field.wf-col {
            label.label for=(field_id(field)) { "After" }
            select.select #(field_id(field)) name=(field.name) {
                option value="" selected[from.is_empty()] { "Any event of the project" }
                @for (choice, label) in &field.choices {
                    option value=(choice) selected[*choice == from] { "Step " (label) }
                }
                @if !from.is_empty() && !field.choices.iter().any(|c| c.0 == from) {
                    option value=(from) selected { (from) " (unknown)" }
                }
            }
            (field_error(data, field))
        }
    }
}

/// The settings every link has, as lines; an action adds its own.
fn link_lines(data: &EditorData, group: &Group, kind: &str) -> Markup {
    let of = |name: &str| find(group, name);
    let value = |field: &Field| shown(&data.base, field);
    html! {
        @if let Some(field) = of("action.type_id").filter(|_| kind == "create_card") {
            @let now = value(field);
            @let words = field.choices.iter().find(|c| c.0 == now).map_or(now.as_str(), |c| c.1.as_str());
            (line("type", field.label, if now.is_empty() { "None" } else { words }, !now.is_empty(),
                &alone(data, field, "")))
        }
        @if let Some(field) = of("action.context").filter(|field| kind == "start_agent" && !value(field).is_empty()) {
            @let now = value(field);
            (line("context", field.label, &now, true, &alone(data, field, "")))
        }
        @if let Some(field) = of("action.postpone_to") {
            @let now = value(field);
            @let words = field.choices.iter().find(|c| c.0 == now).map_or(now.as_str(), |c| c.1.as_str());
            (line("postpone", field.label, if now.is_empty() { "Not postponed" } else { words },
                !now.is_empty(), &alone(data, field, "")))
        }
        @if let (Some(area), Some(issue)) = (of("action.area"), of("action.issue")) {
            @let (a, i) = (value(area), value(issue));
            @let words = match (a.is_empty(), i.is_empty()) {
                (true, true) => "The whole project".to_string(),
                (false, _) => a.clone(),
                (true, false) => format!("Task {i}"),
            };
            (line("applies", "Applies to", &words, !a.is_empty() || !i.is_empty(), &html! {
                (stacked(data, area, area.label))
                (stacked(data, issue, issue.label))
            }))
        }
        @if let Some(field) = of("action.replace") { (flag(data, field, field.label)) }
        @if let Some(field) = of("settle_seconds") {
            @let now = value(field);
            @let usual = default_wait(data, field).unwrap_or(0);
            @let words = match now.parse::<i64>() {
                Ok(seconds) => seconds_words(seconds),
                Err(_) if now.is_empty() && usual == 0 => seconds_words(0),
                Err(_) if now.is_empty() => format!("{}, as usual", seconds_words(usual)),
                Err(_) => now.clone(),
            };
            (line("wait", field.label, &words, !now.is_empty(), &html! {
                (alone(data, field, "seconds"))
                p.hint {
                    @if usual == 0 { "Empty: no wait." }
                    @else { "Empty: waits " (usual) " seconds. 0: no wait." }
                }
            }))
        }
        @if let Some(field) = of("round_limit") {
            @let now = value(field);
            @let words = match now.as_str() {
                "" => "The workflow\u{2019}s limit".to_string(),
                "1" => "Once".to_string(),
                n => format!("{n} times"),
            };
            (line("rounds", "Times for one card", &words, !now.is_empty(), &html! {
                (alone(data, field, "times"))
                p.hint {
                    "How often a card may come this way again before a person is asked. \
                     Empty: the workflow's limit."
                }
            }))
        }
        @if let Some(field) = of("requires_confirmation") { (flag(data, field, "Ask a person first")) }
    }
}

pub fn link_panel(data: &EditorData, i: usize, link: &Value) -> Markup {
    let group = link_group(i, link, &data.base, &data.choices);
    let of = |name: &str| find(&group, name);
    let node = |key: &str| {
        items(&data.base, "nodes")
            .iter()
            .find(|n| text(n, "key") == key)
    };
    let (from, to, on) = (text(link, "from"), text(link, "to"), text(link, "on"));
    let (key, after) = (text(link, "key"), text(link, "after"));
    let trigger = from.is_empty();
    let block = is_block(link);
    let kind = link.get("action").map_or("", |a| text(a, "kind"));
    let starts = matches!(kind, "start_node" | "delegate" | "");
    let completed = on == COMPLETED_KIND;
    // The end of a step's run is asked for as Succeeds, Fails or Either.
    let finished = !trigger && on == "run.finished";

    let event = capital(trigger_words(on));
    let act = capital(action_words(kind));
    let (what, title, sub) = if block {
        let sub = if after.is_empty() {
            format!("When: {}", trigger_words(on))
        } else {
            format!("After {after}")
        };
        ("Action", act.clone(), sub)
    } else if trigger {
        let sub = if starts && !to.is_empty() {
            format!("{act} {to}")
        } else {
            act.clone()
        };
        ("Trigger", event.clone(), sub)
    } else {
        let end = if to.is_empty() { "\u{2026}" } else { to };
        let ends = match cond::form(link.get("condition"))
            .as_ref()
            .and_then(cond::ending)
        {
            Some((_, "success")) => "succeeds",
            Some((_, "failed")) => "fails",
            _ => "is done",
        };
        let sub = match (finished, starts) {
            (true, true) => format!("When {from} {ends}"),
            (true, false) => format!("{act} when {from} {ends}"),
            (false, _) => format!("When: {}", trigger_words(on)),
        };
        ("Link", format!("{from} \u{2192} {end}"), sub)
    };
    let art = html! {
        @if block {
            (listing::tile(role_hue(kind), action_icon(kind)))
        } @else if trigger {
            (tile(None))
        } @else {
            (tile(node(from)))
            span.wf-arrow { (shell::icon(ICON_ARROW)) }
            (tile(node(to)))
        }
    };

    let event_field = html! {
        @if let Some(field) = of("on").filter(|_| !finished) { (stacked(data, field, "When")) }
    };
    let own = html! {
        @for name in wanted(kind) {
            @if let Some(field) = of(name) {
                @if field.kind == Kind::Tests && nothing_to_pick(data, field).is_none() {
                    (tests(data, field))
                }
                @else if *name == "action.column_id" { (stacked(data, field, "Column")) }
                @else { (stacked(data, field, field.label)) }
            }
        }
    };
    let follows = match (after.is_empty(), trigger) {
        (false, _) => after.to_string(),
        (true, true) => "Any event".to_string(),
        (true, false) => format!("Step {from}"),
    };
    let ends = if block || to.is_empty() {
        follows
    } else {
        format!("{follows} \u{2192} {to}")
    };
    // A completed initiative has no step it follows; a `from` left in a draft
    // stays visible so that it can be cleared.
    let from_field = of("from").filter(|_| !completed || !from.is_empty());
    let to_field = of("to").filter(|_| completed || starts);
    let connects = from_field.is_some() || to_field.is_some() || of("after").is_some();

    let menu = html! {
        @if !kind.is_empty() {
            (opens("action", ICON_CHANGE, if block { "Change the action" } else { "Do something else" }))
        }
        @if connects { (opens("ends", listing::ICON_FLOW, "What it connects")) }
        (opens("key", listing::ICON_KEY, "Key"))
    };
    let body = html! {
        @if kind == "refuse_move" {
            p.hint {
                "Asked before a card enters a column, also when it is created there. While \
                 the condition holds, the move is refused, for people and agents."
            }
        }
        @if kind == "require_tests" {
            p.hint {
                "Says which tests are due, as a validation rule does. It does not act by \
                 itself."
            }
        }
        @if let Some(field) = of("action.kind").filter(|_| kind.is_empty()) {
            (stacked(data, field, "What it does"))
        }
        @if block { (own) (event_field) } @else { (event_field) (own) }
        @if let Some(field) = of("branch") { (stacked(data, field, field.label)) }
        @if let Some(field) = of("condition") { (condition(data, field, link)) }
        div.wf-rows {
            @if let Some(field) = of("action.kind").filter(|_| !kind.is_empty()) {
                (rare("action", "Action", &act, &alone(data, field, "")))
            }
            @if connects {
                (rare("ends", "Connects", &ends, &html! {
                    @if let Some(field) = from_field { (from_select(data, field, from)) }
                    @if let Some(field) = of("after") { (stacked(data, field, field.label)) }
                    @if let Some(field) = to_field { (stacked(data, field, field.label)) }
                }))
            }
            @if let Some(field) = of("key") { (rare("key", "Key", key, &alone(data, field, ""))) }
            @if let Some(field) = of("on").filter(|_| finished) {
                (line("event", field.label, &event, false, &alone(data, field, "")))
            }
            (link_lines(data, &group, kind))
        }
    };
    let head = Head {
        label: format!("{what} {key}"),
        art,
        title: &title,
        sub: &sub,
        menu,
    };
    panel(data, &group, head, &body)
}
