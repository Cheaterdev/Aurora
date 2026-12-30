//! Markup of starting a workflow: the template tiles, the page that gives each
//! role of a template an agent, the page that takes a file, and the page that
//! offers a newer version. See `workflow_editor.rs` for the requests.

use aurora_store::auth::Role;
use aurora_store::workflow_templates::{self, Difference, Template};
use maud::{Markup, html};
use serde_json::{Value, json};

use super::forms::flash;
use super::view::{Frame, layout};
use super::workflow_canvas::{role_hue, role_icon, strip, text};
use super::workflow_editor::ImportData;
use super::workflow_editor_view::ICON_BACK;
use super::{listing, shell};

/// How many roles a tile names before it says "+N".
const TILE_ROLES: usize = 4;

/// "Card webhook" for `card-webhook`; the name of a file stays as written.
fn title(template: &str) -> String {
    if workflow_templates::shipped(template).is_none() {
        return template.to_string();
    }
    let words = template.replace('-', " ");
    let mut letters = words.chars();
    letters
        .next()
        .map(|first| first.to_uppercase().chain(letters).collect())
        .unwrap_or_default()
}

fn picture(template: &Template) -> Markup {
    strip(&Value::Object(template.workflow.clone()))
}

/// The templates that come with Aurora and an empty workflow.
pub(super) fn tiles(key: &str) -> Markup {
    html! {
        ul.wf-tiles {
            @for shipped in workflow_templates::shipped_list() {
                li {
                    a.card href={ "/p/" (key) "/workflow-import?template=" (shipped.name) } {
                        span.wf-thumb {
                            @if let Ok(template) = workflow_templates::open(&Value::from(shipped.name)) {
                                (picture(&template))
                            }
                        }
                        span.wf-tile-body {
                            strong { (title(shipped.name)) }
                            span.meta { (shipped.summary) }
                            span.wf-roles {
                                @for role in shipped.roles.iter().take(TILE_ROLES) {
                                    span.val-chip { (role) }
                                }
                                @if shipped.roles.is_empty() {
                                    span.val-chip { "No agent needed" }
                                }
                                @if shipped.roles.len() > TILE_ROLES {
                                    span.val-chip title=(shipped.roles[TILE_ROLES..].join(", ")) {
                                        "+" (shipped.roles.len() - TILE_ROLES)
                                    }
                                }
                            }
                        }
                    }
                }
            }
            li {
                a.card.wf-tile-blank href={ "/p/" (key) "/workflow-new" } {
                    span.wf-thumb { (shell::icon(listing::ICON_PLUS)) }
                    span.wf-tile-body {
                        strong { "Blank" }
                        span.meta { "An empty canvas. Add actions or steps yourself." }
                    }
                }
            }
        }
    }
}

/// The dialog of "New workflow" and "Change".
pub(super) fn new_dialog(key: &str) -> Markup {
    listing::dialog(
        "wf-new",
        false,
        html! {
            div {
                (listing::dialog_parts("wf-new", "New workflow",
                    "Pick one to start from. You can change everything later.", html! {
                    section { (tiles(key)) }
                    footer {
                        a.btn data-variant="ghost" href={ "/p/" (key) "/workflow-import?file=1" } {
                            (shell::icon(listing::ICON_DOCS)) "Import a file\u{2026}"
                        }
                        span.wf-grow {}
                        (listing::cancel())
                    }
                }))
            }
        },
    )
}

pub(super) fn how_button() -> Markup {
    html! {
        button.btn data-variant="ghost" type="button" data-action="open-dialog" data-dialog="wf-how"
            aria-controls="wf-how" {
            (shell::icon(listing::ICON_INFO)) "How it works"
        }
    }
}

pub(super) fn how_dialog() -> Markup {
    let steps = [
        (
            listing::ICON_ZAP,
            "A trigger starts it,",
            "such as a card moving to an unstarted column.",
        ),
        (
            listing::ICON_BOT,
            "A step is an agent",
            "that does its part and passes the card on.",
        ),
        (
            listing::ICON_WRENCH,
            "An action needs no agent:",
            "move the card, comment, add a label or send a webhook.",
        ),
        (
            listing::ICON_POWER,
            "It acts only while it is on.",
            "A new workflow starts switched off; turn it on in the list.",
        ),
    ];
    listing::dialog(
        "wf-how",
        false,
        html! {
            div {
                (listing::dialog_parts("wf-how", "How workflows work",
                    "What happens to a card, and when", html! {
                    section {
                        ul.val-steps {
                            @for (icon, about, rest) in steps {
                                li {
                                    span.project-tile aria-hidden="true" { (shell::icon(icon)) }
                                    div { strong { (about) } p { (rest) } }
                                }
                            }
                        }
                    }
                    footer { button.btn type="button" data-action="close-dialog" { "Done" } }
                }))
            }
        },
    )
}

pub fn import(data: &ImportData) -> Markup {
    let key = &data.shell.project.key;
    let update = data
        .offer
        .as_ref()
        .and_then(|offer| offer.update.as_ref().map(|update| (offer, update)));
    let (heading, about) = match (&data.template, &update) {
        (Some(template), Some((offer, update))) => (
            format!("Update {}", offer.workflow.definition.name),
            format!(
                "The {} template went from version {} to {}",
                title(&template.name),
                update.from_version,
                offer.template_version
            ),
        ),
        (Some(template), None) if data.updating() => (
            "Update workflow".to_string(),
            format!(
                "To version {} of the {} template",
                template.version,
                title(&template.name)
            ),
        ),
        (Some(template), None) => (
            "New workflow".to_string(),
            format!("From the {} template", title(&template.name)),
        ),
        (None, _) => (
            "Import a workflow".to_string(),
            "A file somebody exported from Aurora".to_string(),
        ),
    };
    let mut frame = Frame::new(&heading, "workflows");
    frame.user = Some(&data.shell.user);
    frame.project = Some(&data.shell.project);
    layout(
        &frame,
        html! {
            section.page.projects-page.cards-page.wf-import-page {
                a.wf-back href={ "/p/" (key) "/workflows" } { (shell::icon(ICON_BACK)) "Workflows" }
                (listing::head(&heading, Some(html! { (about) }), html! {}))
                (flash(data.shell.notice, data.shell.error.as_deref()))
                @match &data.template {
                    Some(template) => (set_up(data, template)),
                    None => (take_file(data)),
                }
            }
        },
    )
}

/// One sentence on what a template does.
fn about(template: &Template) -> &str {
    workflow_templates::shipped_list()
        .into_iter()
        .find(|shipped| shipped.name == template.name)
        .map_or(template.description.as_str(), |shipped| shipped.summary)
}

/// The form that sends a template:the update it was offered as, or its name
/// and an agent for each role.
fn set_up(data: &ImportData, template: &Template) -> Markup {
    let key = &data.shell.project.key;
    let form = &data.form;
    let update = data.offer.as_ref().and_then(|o| o.update.as_ref());
    let updating = data.updating();
    let roles = update.map_or(&template.roles, |u| &u.unmapped_roles);
    let hooks = update.map_or(&template.webhooks, |u| &u.unmapped_webhooks);
    let asks_plan = !updating
        && template
            .workflow
            .get("plan_label")
            .is_some_and(|label| !label.is_null());
    html! {
        @if update.is_some_and(|u| u.edited_here) {
            div.alert role="status" {
                (shell::icon(listing::ICON_WARN))
                h2 { "You edited this workflow" }
                section { p { "Updating replaces those edits." } }
            }
        }
        form.wf-setup method="post" action={ "/p/" (key) "/workflow-import" } data-busy {
            input type="hidden" name="request_id" value=(data.shell.request_id);
            input type="hidden" name="template" value=(form.template);
            @if updating {
                input type="hidden" name="name" value=(form.name);
                input type="hidden" name="roles" value=(form.roles);
                input type="hidden" name="webhooks" value=(form.webhooks);
                input type="hidden" name="update"
                    value=(update.map_or_else(|| form.update.clone(), |u| u.workflow_version.to_string()));
            }
            section.card.dash-card.set-card {
                @if let Some(update) = update {
                    header {
                        div.set-title {
                            h2 {
                                "What changes "
                                span.badge data-variant="secondary" { (update.differences.len()) }
                            }
                        }
                    }
                }
                section {
                    @if let Some(update) = update {
                        (differences(&update.differences))
                    } @else {
                        div.wf-pick {
                            span.wf-thumb { (picture(template)) }
                            div {
                                h2 {
                                    (title(&template.name))
                                    span.badge data-variant="secondary" { "version " (template.version) }
                                }
                                p { (about(template)) }
                            }
                            @if !updating {
                                button.btn data-variant="outline" data-size="sm" type="button"
                                    data-action="open-dialog" data-dialog="wf-new" aria-controls="wf-new" {
                                    "Change"
                                }
                            }
                        }
                    }
                    @if !updating {
                        div.field {
                            label.label for="wf-name" { "Name" }
                            input.input #wf-name type="text" name="name" maxlength="80" required
                                value=(if form.name.is_empty() { &template.name } else { &form.name });
                        }
                    }
                    @if asks_plan {
                        div.field {
                            label.label for="wf-plan" { "Planning document" }
                            input.input #wf-plan type="text" name="plan_document" inputmode="numeric"
                                required value=(form.plan_document) aria-describedby="wf-plan-hint";
                            p.hint #wf-plan-hint { "Its number, from the address of the document" }
                        }
                    }
                    @if !roles.is_empty() {
                        (cast(data, template, roles, updating && update.is_none()))
                    }
                    @if !hooks.is_empty() {
                        (endpoints(data, hooks, updating && update.is_none()))
                    }
                }
                footer {
                    span.wf-need role="status" { (need(data, roles, updating && update.is_none())) }
                    a.btn data-variant="outline" href={ "/p/" (key) "/workflows" } { "Cancel" }
                    button.btn type="submit" {
                        @if updating { "Update to version " (template.version) } @else { "Create workflow" }
                    }
                }
            }
        }
        @if !updating { (new_dialog(key)) }
    }
}

/// One list per webhook of the file with the project's that takes its place.
fn endpoints(data: &ImportData, names: &[String], optional: bool) -> Markup {
    let key = &data.shell.project.key;
    html! {
        div.field {
            span.label { "Which webhook to send to" }
            @if data.webhooks.is_empty() {
                p.hint {
                    "This project has no webhook yet. The owner adds one under "
                    a href={ "/p/" (key) "/settings/webhooks" } { "Webhooks" } " in the project settings."
                }
            }
            @for name in names {
                @let chosen = data.form.webhook_of(name).unwrap_or(name);
                label.label { (name) }
                select.select name={ "webhook." (name) } aria-label={ "Webhook for " (name) }
                    required[!optional] {
                    option value="" { (if optional { "As it is now" } else { "Choose a webhook" }) }
                    @for here in &data.webhooks {
                        option value=(here) selected[!optional && here.eq_ignore_ascii_case(chosen)] { (here) }
                    }
                }
            }
        }
    }
}

/// How many roles still need an agent; the script keeps it right.
fn need(data: &ImportData, roles: &[String], optional: bool) -> String {
    let open = roles
        .iter()
        .filter(|role| data.form.agent_of(role).is_none())
        .count();
    match open {
        _ if optional => String::new(),
        0 => String::new(),
        1 => "1 role needs an agent".to_string(),
        n => format!("{n} roles need an agent"),
    }
}

/// One row per role with the agent that takes it.
fn cast(data: &ImportData, template: &Template, roles: &[String], optional: bool) -> Markup {
    html! {
        div.field {
            span.label #wf-cast { "Who does each role" }
            @if data.agents.is_empty() {
                div.alert role="note" {
                    (shell::icon(listing::ICON_WARN))
                    h2 { "No agent works on this project yet" }
                    section {
                        p {
                            @if data.shell.user.role == Role::Owner {
                                a href="/settings/teams" { "Add one in Settings" }
                                ", then come back."
                            } @else {
                                "Ask the owner of this server to add one."
                            }
                        }
                    }
                }
            }
            ul.wf-cast aria-labelledby="wf-cast" {
                @for role in roles {
                    @let chosen = data.form.agent_of(role);
                    li {
                        (listing::tile(role_hue(role), role_icon(&json!({ "role": role }))))
                        div {
                            strong { (role) }
                            span.meta { (role_about(template, role)) }
                        }
                        select.select name={ "role." (role) } aria-label={ "Team for " (role) }
                            required[!optional] {
                            option value="" { (if optional { "As it is now" } else { "Choose an agent" }) }
                            @for agent in &data.agents {
                                option value=(agent) selected[chosen == Some(agent)] { (agent) }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// What a role does: a sentence for the roles of the shipped templates, else
/// the steps it takes.
fn role_about(template: &Template, role: &str) -> String {
    if workflow_templates::shipped(&template.name).is_some() {
        let known = match role {
            "Coordinator" => "Sorts new cards that wait in the wanted column",
            "Planner" => "Writes the plan; reviews a request to remove a card",
            "Splitter" => "Cuts a big plan into smaller cards",
            "Dispatcher" => "Checks that a card is ready to build",
            "Builder" => "Builds the card and says what changed",
            "Validator" => "Reviews the work against the plan",
            "Tester" => "Tests the work and reports",
            _ => "",
        };
        if !known.is_empty() {
            return known.to_string();
        }
    }
    let steps: Vec<&str> = template
        .workflow
        .get("nodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|node| text(node, "role").trim().eq_ignore_ascii_case(role))
        .map(|node| text(node, "key"))
        .collect();
    let word = if steps.len() == 1 { "Step" } else { "Steps" };
    format!("{word} {}", steps.join(", "))
}

/// A changed place in words, for the ones a person meets on the canvas.
fn place(path: &str) -> String {
    let path = path.strip_prefix("workflow.").unwrap_or(path);
    let known = match path {
        "description" => "Description",
        "round_limit" => "Rounds before a person decides",
        "budget.max_runs_per_day" => "Runs a day, at most",
        "budget.max_runs_per_workflow_run" => "Runs for one card, at most",
        _ => "",
    };
    if !known.is_empty() {
        return known.to_string();
    }
    for (list, word) in [("nodes[", "Step"), ("links[", "Link")] {
        if let Some((name, rest)) = path.strip_prefix(list).and_then(|p| p.split_once(']')) {
            let rest = rest.trim_start_matches('.').replace('_', " ");
            return if rest.is_empty() {
                format!("{word} {name}")
            } else {
                format!("{word} {name}: {rest}")
            };
        }
    }
    path.to_string()
}

fn value_words(value: &Value) -> String {
    let words = match value {
        Value::Null => return "not there".to_string(),
        Value::String(words) if words.is_empty() => return "empty".to_string(),
        Value::String(words) => words.clone(),
        Value::Object(fields) => {
            let word = |key: &str| fields.get(key).and_then(Value::as_str);
            match (word("role"), word("on"), word("to")) {
                (Some(role), _, _) => format!("done by {role}"),
                (None, Some(_), Some(to)) => format!("leads to {to}"),
                _ => value.to_string(),
            }
        }
        other => other.to_string(),
    };
    if words.chars().count() > 140 {
        words.chars().take(140).chain(['\u{2026}']).collect()
    } else {
        words
    }
}

/// Whether a value only spells out "nothing" or "off".
fn says_nothing(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(on) => !on,
        Value::Number(_) => false,
        Value::String(words) => words.is_empty() || words == "none",
        Value::Array(items) => items.iter().all(says_nothing),
        Value::Object(fields) => fields.values().all(says_nothing),
    }
}

fn differences(all: &[Difference]) -> Markup {
    // An exported file writes out what a hand-written one leaves away.
    let (spelled_out, real): (Vec<_>, Vec<_>) = all
        .iter()
        .partition(|d| says_nothing(&d.before) && says_nothing(&d.after));
    html! {
        (difference_rows(&real))
        @if !spelled_out.is_empty() {
            details.wf-paste {
                summary { (spelled_out.len()) " more, only written out as empty or off" }
                (difference_rows(&spelled_out))
            }
        }
    }
}

fn difference_rows(rows: &[&Difference]) -> Markup {
    html! {
        ul.wf-diff {
            @for difference in rows {
                li {
                    strong { (place(&difference.path)) }
                    span.wf-was data-gone[difference.before.is_null()] { (value_words(&difference.before)) }
                    (shell::icon(super::workflow_editor_view::ICON_ARROW))
                    span { (value_words(&difference.after)) }
                }
            }
        }
    }
}

fn take_file(data: &ImportData) -> Markup {
    let key = &data.shell.project.key;
    html! {
        form.wf-setup method="post" action={ "/p/" (key) "/workflow-import" } data-busy {
            input type="hidden" name="step" value="roles";
            section.card.dash-card.set-card {
                section {
                    div.wf-drop {
                        (shell::icon(listing::ICON_DOCS))
                        span.wf-drop-name role="status" { "Drop a workflow file here" }
                        label.btn data-variant="outline" data-size="sm" {
                            "Choose a file"
                            input.sr-only type="file" accept=".json,application/json";
                        }
                    }
                    details.wf-paste open[!data.form.template.is_empty()] {
                        summary { "Paste its text instead" }
                        textarea.textarea.json-box name="template" rows="10" spellcheck="false"
                            aria-label="Workflow file text"
                            placeholder="{ \"format\": \"aurora.workflow-template\", \u{2026} }" {
                            "\n" (data.form.template)
                        }
                    }
                }
                footer {
                    a.btn data-variant="outline" href={ "/p/" (key) "/workflows" } { "Cancel" }
                    button.btn type="submit" { "Next: choose agents" }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_is_said_in_words() {
        assert_eq!(
            place("workflow.round_limit"),
            "Rounds before a person decides"
        );
        assert_eq!(place("workflow.nodes[check]"), "Step check");
        assert_eq!(
            place("workflow.nodes[check].message"),
            "Step check: message"
        );
        assert_eq!(place("workflow.plan_label"), "plan_label");
        assert_eq!(value_words(&Value::Null), "not there");
        assert_eq!(value_words(&json!({ "role": "Tester" })), "done by Tester");
        assert!(says_nothing(&json!({ "mode": "none", "cards": [] })));
        assert!(!says_nothing(&json!({ "max": 0 })));
        assert_eq!(title("card-webhook"), "Card webhook");
        assert_eq!(title("my-own"), "my-own");
    }
}
