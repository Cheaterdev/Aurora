//! Markup of the agent contexts pages (see `contexts.rs`).

use aurora_store::contexts::{
    Context, MAX_INSTRUCTIONS_CHARS, MAX_NAME_CHARS, MAX_RULES, Rule, RuleKind, Rules, Usage,
};
use maud::{Markup, html};

use super::contexts::{Action, ConfirmData, EditData, ListData, Row};
use super::forms::{FieldError, error_summary, field_error, field_of, flash, label_text};
use super::settings_view::{tab_head, tab_page};
use super::time::{ago, utc_iso, utc_text};
use super::view::cost_text;
use super::{listing, shell};

use aurora_store::auth::User;

/// Rows for new rules at the end of the rules form.
const SPARE_RULE_ROWS: usize = 2;

/// The contexts pages open under Settings › Agents.
fn in_settings(title: &str, user: &User, body: Markup) -> Markup {
    tab_page(title, "contexts", user, "agents", body)
}

fn crumbs(agent_id: i64, agent_name: &str, context: Option<&str>) -> Markup {
    html! {
        nav.breadcrumb.crumbs aria-label="Breadcrumb" {
            ol {
                li { a href="/settings/agents" { "Agents" } }
                li aria-hidden="true" { "\u{a0}/\u{a0}" }
                li { a href={ "/agents/" (agent_id) } { (agent_name) } }
                li aria-hidden="true" { "\u{a0}/\u{a0}" }
                @if let Some(text) = context {
                    li { a href={ "/agents/" (agent_id) "/contexts" } { "Contexts" } }
                    li aria-hidden="true" { "\u{a0}/\u{a0}" }
                    li { span aria-current="page" { (text) } }
                } @else {
                    li { span aria-current="page" { "Contexts" } }
                }
            }
        }
    }
}

/// The two fields of a context form and the word a refusal uses for each.
const CONTEXT_FIELDS: [(&str, &str); 2] =
    [("ctx-name", "name"), ("ctx-instructions", "instruction")];

/// The notice and refusal at the top of a page. A refusal about a field of the
/// form whose text came back (`typed`) goes to the error summary and under the
/// field instead; the field's id is returned.
fn messages(
    notice: Option<&str>,
    error: Option<&str>,
    typed: bool,
) -> (Markup, Option<&'static str>) {
    let bad = error
        .filter(|_| typed)
        .and_then(|text| field_of(text, &CONTEXT_FIELDS));
    let summary = match (bad, error) {
        (Some(id), Some(text)) => error_summary(&[FieldError {
            id,
            label: if id == "ctx-name" {
                "Name"
            } else {
                "Instructions"
            },
            message: text,
        }]),
        _ => html! {},
    };
    let shown = if bad.is_some() { None } else { error };
    (
        html! {
            (summary)
            (flash(notice, shown))
        },
        bad,
    )
}

/// The text of the refusal when it belongs under `id`.
fn under<'a>(bad: Option<&str>, id: &str, error: Option<&'a str>) -> Option<&'a str> {
    error.filter(|_| bad == Some(id))
}

fn author_text(name: &str, kind: &str) -> String {
    if kind == "agent" {
        format!("{name} (agent)")
    } else {
        name.to_string()
    }
}

fn counter(text: &str) -> usize {
    text.chars().count()
}

/// The instructions box with its counter and live preview.
fn instructions_box(agent_id: i64, text: &str, preview: &str, error: Option<&str>) -> Markup {
    html! {
        div.context-editor-columns {
            div.field {
                label for="ctx-instructions" { (label_text("Instructions", false)) }
                // The newline first: a browser drops one at the start of a textarea.
                textarea.textarea #ctx-instructions name="instructions" rows="10"
                    maxlength=(MAX_INSTRUCTIONS_CHARS)
                    data-preview-url={ "/agents/" (agent_id) "/contexts/preview" }
                    aria-invalid=[error.map(|_| "true")]
                    aria-describedby=(if error.is_some() { "ctx-instructions-error ctx-counter" } else { "ctx-counter" }) { "\n" (text) }
                (field_error("ctx-instructions", error))
                p.hint #ctx-counter data-max=(MAX_INSTRUCTIONS_CHARS) {
                    span data-count { (counter(text)) }
                    " of " (MAX_INSTRUCTIONS_CHARS) " characters. Told to the agent in the first "
                    "message of a run that starts this context fresh, and again after an edit."
                }
            }
            div.field {
                span.label-like id="ctx-preview-label" { "Preview: how it appears in the first message" }
                pre.ctx-preview #ctx-preview aria-labelledby="ctx-preview-label" aria-live="polite" {
                    (preview)
                }
            }
        }
    }
}

fn context_name(name: &str, error: Option<&str>) -> Markup {
    html! {
        div.field {
            label.label for="ctx-name" { (label_text("Name", true)) }
            input.input #ctx-name name="name" required maxlength=(MAX_NAME_CHARS) value=(name)
                aria-invalid=[error.map(|_| "true")]
                aria-describedby=[error.map(|_| "ctx-name-error")];
            (field_error("ctx-name", error))
        }
    }
}

fn rule_target(name: &str, rows: &[Row], single: bool) -> Markup {
    // The same match the runner makes: the exact name first, else any case.
    let found = rows
        .iter()
        .filter(|row| row.context.name.to_lowercase() == name.to_lowercase())
        .min_by_key(|row| (row.context.name != name, row.context.id))
        .map(|row| &row.context);
    html! {
        @match found {
            None => {
                span.hint {
                    @if single {
                        "no such context; a single-context agent keeps its one context"
                    } @else {
                        "will be created on first use"
                    }
                }
            }
            Some(context) if context.status == "archived" => {
                span.form-error { "archived: a run will fail. Choose another context" }
            }
            Some(context) => {
                a href={ "/agents/" (context.agent_id) "/contexts/" (context.id) } { "exists" }
            }
        }
    }
}

fn rules_section(data: &ListData) -> Markup {
    let agent_id = data.agent.id;
    let single = data.agent.context_mode == "single";
    let shown: &Rules = data.rules_draft.as_ref().unwrap_or(&data.rules);
    let blank = Rule {
        kind: RuleKind::Label,
        value: String::new(),
        context: String::new(),
    };
    let total = shown.rules.len() + SPARE_RULE_ROWS;
    html! {
        details.context-settings.surface-card open[data.rules_draft.is_some()] {
            summary { "Routing rules" }
            p.hint {
                "Which context a run uses when nobody picks one. The first rule that matches "
                "the issue wins; otherwise the default. A name that does not exist is created "
                "empty the first time a run needs it."
            }
            form.context-form method="post" action={ "/agents/" (agent_id) "/context-rules" } data-busy="Saving\u{2026}" {
                input type="hidden" name="request_id" value=(data.request_id);
                div.table-wrap {
                    table.ctx-table {
                        caption.sr-only { "Rules, in the order they are tried" }
                        thead {
                            tr {
                                th scope="col" { "Order" }
                                th scope="col" { "When the issue has" }
                                th scope="col" { "Named" }
                                th scope="col" { "Use the context" }
                                th scope="col" { "State" }
                                th scope="col" { "Remove" }
                            }
                        }
                        tbody {
                            @for index in 0..total {
                                @let rule = shown.rules.get(index).unwrap_or(&blank);
                                @let spare = index >= shown.rules.len();
                                tr {
                                    td {
                                        input.input type="number" min="1" name={ "rule_order_" (index) }
                                            value=(index + 1) aria-label="Order";
                                    }
                                    td {
                                        select.select name={ "rule_kind_" (index) } aria-label="Kind" {
                                            option value="label"
                                                selected[rule.kind == RuleKind::Label] { "the label" }
                                            option value="issue_type"
                                                selected[rule.kind == RuleKind::IssueType] { "the type" }
                                        }
                                    }
                                    td {
                                        input.input name={ "rule_value_" (index) } value=(rule.value)
                                            maxlength=(MAX_NAME_CHARS) aria-label="Label or type name";
                                    }
                                    td {
                                        input.input name={ "rule_context_" (index) } value=(rule.context)
                                            maxlength=(MAX_NAME_CHARS) aria-label="Context name";
                                    }
                                    td {
                                        @if spare || rule.context.is_empty() {
                                            span.hint { (if spare { "new rule" } else { "" }) }
                                        } @else {
                                            (rule_target(&rule.context, &data.rows, single))
                                        }
                                    }
                                    td {
                                        @if !spare {
                                            input type="checkbox" name={ "rule_remove_" (index) }
                                                value="yes" aria-label="Remove this rule";
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                @if shown.rules.len() >= MAX_RULES {
                    p.hint { "At most " (MAX_RULES) " rules." }
                }
                div.field {
                    label for="rules-default" { "Default context (when no rule matches)" }
                    input.input #rules-default name="default_context"
                        value=(shown.default_context.as_deref().unwrap_or(""))
                        maxlength=(MAX_NAME_CHARS);
                    @if let Some(name) = &shown.default_context {
                        p.hint { (rule_target(name, &data.rows, single)) }
                    }
                }
                div.row { button.btn type="submit" { "Save rules" } }
            }
        }
    }
}

fn tasks_cell(usage: &Usage) -> Markup {
    html! {
        @if usage.issues.is_empty() {
            span.hint { "none" }
        } @else {
            @for (index, (key, number)) in usage.issues.iter().enumerate() {
                @if index > 0 { ", " }
                a href={ "/p/" (key) "/" (number) } { (key) "-" (number) }
            }
            @let more = usage.issue_count - i64::try_from(usage.issues.len()).unwrap_or(0);
            @if more > 0 { " and " (more) " more" }
        }
    }
}

fn cost_cell(usage: &Usage) -> Markup {
    html! {
        @if usage.runs == 0 {
            span.hint { "no runs" }
        } @else if usage.runs_with_cost == 0 {
            span.hint { "not reported" }
        } @else {
            (cost_text(usage.cost_micros))
            @if usage.runs_with_cost < usage.runs {
                " " span.hint { "(" (usage.runs_with_cost) " of " (usage.runs) " runs reported cost)" }
            }
        }
    }
}

fn instructions_state(context: &Context) -> Markup {
    html! {
        "v" (context.instructions_version) " by "
        (author_text(&context.instructions_by.name, &context.instructions_by.kind))
        @if !context.instructions_approved {
            " " span.chip.chip-warn { "waiting for approval" }
        } @else if let Some(by) = &context.instructions_approved_by {
            " " span.hint { "approved by " (by.name) }
        }
    }
}

fn context_row(row: &Row, now: i64) -> Markup {
    let context = &row.context;
    let archived = context.status == "archived";
    let href = format!("/agents/{}/contexts/{}", context.agent_id, context.id);
    html! {
        article.item data-variant="outline" data-context-id=(context.id) data-status=(context.status) {
            figure { (listing::tile(if archived { 6 } else { 4 }, listing::ICON_BRAIN)) }
            section {
                h2 {
                    a href=(href) { (context.name) }
                    span.badge data-variant="outline" { (context.status) }
                }
                p.meta { (instructions_state(context)) }
                p.meta {
                    (row.usage.runs) " runs"
                    " · last used "
                    @if let Some(used) = context.last_used {
                        time datetime=(utc_iso(used)) title=(utc_text(used)) { (ago(now, used)) }
                    } @else { "never" }
                }
                details.context-usage {
                    summary { "Usage and history" }
                    dl.facts {
                        dt { "Author" }
                        dd {
                            (author_text(&context.created_by.name, &context.created_by.kind))
                            @if context.created_by_rule { " (created by rule)" }
                        }
                        dt { "Tasks" } dd { (tasks_cell(&row.usage)) }
                        dt { "Restarts" }
                        dd {
                            (context.restarts)
                            @if let Some(time) = context.restarted_at { " (last " (ago(now, time)) ")" }
                        }
                        dt { "Cost" } dd { (cost_cell(&row.usage)) }
                    }
                }
            }
            aside {
                a.btn data-variant="outline" data-size="sm" href=(href)
                    aria-label={ "Open " (context.name) } { "Open" }
            }
        }
    }
}

pub fn list(data: &ListData) -> Markup {
    let agent = &data.agent;
    let title = format!("Contexts of {}", agent.name);
    let typed = data.rules_draft.is_none()
        && !(data.draft.name.is_empty() && data.draft.instructions.is_empty());
    let create_failed = data.error.is_some() && data.rules_draft.is_none();
    let (top, bad) = messages(data.notice, data.error.as_deref(), typed);
    in_settings(
        &title,
        &data.user,
        html! {
            article.projects-page.list-page.contexts-page data-agent-id=(agent.id) {
                (crumbs(agent.id, &agent.name, None))
                (tab_head("Contexts", Some(html! {
                    (listing::count(data.rows.len(), "context", "contexts")) " · "
                    (agent.context_mode) "-context agent"
                }), html! {
                    button.btn type="button" data-action="open-dialog" data-dialog="context-new"
                        aria-controls="context-new" {
                        (shell::icon(listing::ICON_PLUS)) "New context"
                    }
                }))
                @if !create_failed { (top.clone()) }
                @if data.rows.is_empty() {
                    div.empty {
                        header {
                            figure { (shell::icon(listing::ICON_BRAIN)) }
                            h2 { "No contexts yet" }
                            p { "Create a context or let a routing rule create one on first use." }
                        }
                    }
                } @else {
                    div.item-group {
                        @for row in &data.rows { (context_row(row, data.now)) }
                    }
                }
                (listing::dialog("context-new", create_failed, html! {
                    form.context-form method="post" action={ "/agents/" (agent.id) "/contexts" }
                        data-busy="Creating\u{2026}" {
                        (listing::dialog_parts("context-new", "New context",
                            "Give this context a name and the instructions the agent uses when starting fresh.",
                            html! {
                                input type="hidden" name="request_id" value=(data.request_id);
                                section {
                                    @if create_failed { (top) }
                                    (context_name(&data.draft.name, under(bad, "ctx-name", data.error.as_deref())))
                                    (instructions_box(
                                        agent.id, &data.draft.instructions, &data.preview,
                                        under(bad, "ctx-instructions", data.error.as_deref()),
                                    ))
                                }
                                footer {
                                    (listing::cancel())
                                    button.btn type="submit" { "Create context" }
                                }
                            }))
                    }
                }))
                (rules_section(data))
            }
        },
    )
}

pub fn edit(data: &EditData) -> Markup {
    let agent = &data.agent;
    let context = &data.row.context;
    let title = format!("{} \u{2013} {}", context.name, agent.name);
    let archived = context.status == "archived";
    let (name, text) = match &data.draft {
        Some(draft) => (draft.name.as_str(), draft.instructions.as_str()),
        None => (context.name.as_str(), context.instructions.as_str()),
    };
    let base = format!("/agents/{}/contexts/{}", agent.id, context.id);
    let deletable = archived || (context.last_used.is_none() && data.row.usage.runs == 0);
    let (top, bad) = messages(data.notice, data.error.as_deref(), data.draft.is_some());
    in_settings(
        &title,
        &data.user,
        html! {
            article.projects-page.list-page.contexts-page data-agent-id=(agent.id) {
                (crumbs(agent.id, &agent.name, Some(&context.name)))
                (tab_head(&context.name, Some(html! {
                    span.badge data-variant="outline" { (context.status) }
                    " " (instructions_state(context))
                    @if context.has_session { " · saved session" }
                }), html! {}))
                (top)
                details.context-settings.surface-card {
                    summary { "Activity" }
                    dl.facts {
                        dt { "Author" }
                        dd {
                            (author_text(&context.created_by.name, &context.created_by.kind))
                            @if context.created_by_rule { " (created by a rule)" }
                            ", " (utc_text(context.created))
                        }
                        dt { "Instructions" } dd { (instructions_state(context)) }
                        dt { "Last used" }
                        dd {
                            @if let Some(time) = context.last_used {
                                (ago(data.now, time)) " (" (utc_text(time)) ")"
                            } @else { "never" }
                        }
                        dt { "Runs" } dd { (data.row.usage.runs) }
                        dt { "Tasks" } dd { (tasks_cell(&data.row.usage)) }
                        dt { "Restarts" }
                        dd {
                            (context.restarts)
                            @if let Some(time) = context.restarted_at { " (last " (ago(data.now, time)) ")" }
                        }
                        dt { "Cost" } dd { (cost_cell(&data.row.usage)) }
                    }
                }
                @if !context.instructions_approved && !archived {
                    section.approval aria-labelledby="approval-heading" {
                        h2 #approval-heading { "Waiting for approval" }
                        p {
                            (author_text(&context.instructions_by.name, &context.instructions_by.kind))
                            " wrote version " (context.instructions_version)
                            ". Runs are not told these instructions until a person approves them. Read them first:"
                        }
                        pre.ctx-preview { (context.instructions) }
                        form method="post" action={ (base) "/approve" } data-busy="Approving\u{2026}" {
                            input type="hidden" name="request_id" value=(data.request_id);
                            input type="hidden" name="version" value=(context.instructions_version);
                            button.btn type="submit" { "Approve these instructions" }
                        }
                    }
                }
                @if archived {
                    p.hint { "An archived context cannot be edited and no rule can pick it." }
                } @else {
                    form.context-form method="post" action={ (base) "/save" } data-busy="Saving\u{2026}" {
                        input type="hidden" name="request_id" value=(data.request_id);
                        input type="hidden" name="base_version" value=(context.instructions_version);
                        (context_name(name, under(bad, "ctx-name", data.error.as_deref())))
                        (instructions_box(
                            agent.id,
                            text,
                            &data.preview,
                            under(bad, "ctx-instructions", data.error.as_deref()),
                        ))
                        div.row {
                            p.hint { "Saving new instructions makes version " (context.instructions_version + 1) "." }
                            button.btn type="submit" { "Save changes" }
                        }
                    }
                }
                details.context-settings.surface-card {
                    summary { "Versions of the instructions" }
                    @if data.history.is_empty() {
                        p.empty { "No record of changes is kept any more." }
                    } @else {
                        ol.run-list reversed {
                            @for revision in &data.history {
                                li {
                                    "Version " (revision.version) " by " (revision.by) ", "
                                    time datetime=(utc_iso(revision.time)) { (utc_text(revision.time)) }
                                }
                            }
                        }
                        p.hint { "Earlier texts are not kept; only who changed them and when." }
                    }
                }
                section.context-settings.surface-card aria-labelledby="actions-heading" {
                    header.holder-head { h2 #actions-heading { "Actions" } }
                    div.row {
                        @if !archived {
                            a.btn data-variant="outline" href={ (base) "/confirm/reset" } { "Reset\u{2026}" }
                            a.btn data-variant="outline" href={ (base) "/confirm/archive" } { "Archive\u{2026}" }
                        }
                        @if deletable {
                            a.btn.danger data-variant="outline" href={ (base) "/confirm/delete" } { "Delete\u{2026}" }
                        }
                    }
                    @if !deletable {
                        p.hint { "Archive this context before deleting it: it has been used." }
                    }
                }
            }
        },
    )
}

pub fn confirm(data: &ConfirmData) -> Markup {
    let agent = &data.agent;
    let context = &data.context;
    let (title, consequence, button) = match data.action {
        Action::Reset => (
            "Reset this context?",
            "The saved session is dropped: the next run starts fresh and is told the instructions again. This cannot be undone.",
            "Reset",
        ),
        Action::Archive => (
            "Archive this context?",
            "The saved session is dropped and no run can use or be sent to this context any more; a rule that names it will make runs fail until you change the rule. This cannot be undone.",
            "Archive",
        ),
        Action::Delete => (
            "Delete this context?",
            "The context and its instructions are removed for good. Past runs keep its name. This cannot be undone.",
            "Delete",
        ),
    };
    let back = format!("/agents/{}/contexts/{}", agent.id, context.id);
    in_settings(
        title,
        &data.user,
        html! {
            section.card-form.surface-card {
                h2 #settings-tab-heading { (title) }
                p { strong { (context.name) } " of " (agent.name) }
                p { (consequence) }
                form method="post" action={ (back) "/" (data.action.word()) } data-busy="Working\u{2026}" {
                    input type="hidden" name="request_id" value=(data.request_id);
                    div.row {
                        button.btn data-variant="destructive" type="submit" name="confirm" value="yes" { (button) }
                        a.btn data-variant="outline" href=(back) { "Cancel" }
                    }
                }
            }
        },
    )
}
