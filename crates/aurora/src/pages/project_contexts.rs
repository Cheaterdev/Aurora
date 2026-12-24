use aurora_store::agents;
use aurora_store::auth::{self, Principal, Role, User};
use aurora_store::ideas::{self, Approver};
use aurora_store::project_contexts::{self, ContextAgent, LegacySource, ProjectContext, Provider};
use aurora_store::{Store, now_millis, projects};
use axum::extract::{Path, Query, RawQuery, State};
use axum::response::Redirect;
use axum::{Extension, Form};
use maud::{Markup, html};
use serde::Deserialize;

use super::contexts::{apply, fresh_request_id};
use super::view::{Frame, layout};
use super::{PageResult, listing, no_store, ok, shell};
use crate::routes::ApiError;

const ICON_PLUS: &str = "M12 5v14 M5 12h14";
const ICON_AGENTS: &str = "M4 8h16v11H4z M12 4v4 M8 13h.01 M16 13h.01";

#[derive(Deserialize)]
pub(super) struct SetupQuery {
    setup: Option<i64>,
    tab: Option<String>,
}

struct AgentOption {
    id: i64,
    name: String,
    provider: Option<Provider>,
    enabled: bool,
}

/// Older addresses (`/p/{key}/contexts`, `/p/{key}/areas`) and the bare
/// project settings lead to the page.
pub(super) async fn moved(Path(key): Path<String>, RawQuery(query): RawQuery) -> Redirect {
    let query = query.map(|query| format!("?{query}")).unwrap_or_default();
    Redirect::to(&format!("/p/{key}/settings/contexts{query}"))
}

pub(super) async fn page(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    Query(query): Query<SetupQuery>,
) -> PageResult {
    let owner = project_contexts::can_manage(&actor);
    let (user, project, contexts, agents, legacy, shared, approvers, people) = store
        .read(move |conn| {
            let user = auth::get_user(conn, actor.user_id)?;
            let project = projects::get_project(conn, &key)?;
            let contexts = project_contexts::list(conn, &key)?;
            let agents = agents::list_agents(conn, &actor)?
                .into_iter()
                .filter(|agent| agent.projects.contains(&project.key))
                .map(|agent| AgentOption {
                    id: agent.id,
                    name: agent.name,
                    enabled: agent.enabled,
                    provider: agent
                        .private
                        .as_ref()
                        .and_then(|settings| project_contexts::provider(&settings.command)),
                })
                .collect::<Vec<_>>();
            let legacy = if owner {
                project_contexts::legacy_sources(conn, &key, &actor)?
            } else {
                Vec::new()
            };
            let shared = aurora_store::write_limit::shared_paths(conn, project.id)?;
            let approvers = ideas::list_approvers(conn, &key)?;
            // Owners approve without an entry; agents never approve.
            let people = if owner {
                auth::list_users(conn)?
                    .into_iter()
                    .filter(|user| user.kind == "human" && user.role == Role::Member)
                    .filter(|user| !approvers.iter().any(|a| a.user_id == user.id))
                    .collect()
            } else {
                Vec::new()
            };
            Ok((
                user, project, contexts, agents, legacy, shared, approvers, people,
            ))
        })
        .await?;
    let mut frame = Frame::new("Project contexts", "project-contexts");
    frame.user = Some(&user);
    frame.project = Some(&project);
    Ok(no_store(ok(layout(
        &frame,
        html! {
            section.page.projects-page.list-page.project-contexts-page {
                (head(&project.key, html! {
                    @if !legacy.is_empty() {
                        (setup_button("context-import", "Import legacy contexts", None, false))
                    }
                    @if owner && !contexts.is_empty() {
                        (setup_button("context-new", "New context", Some(ICON_PLUS), true))
                    }
                }))
                (tabs(&project.key, "contexts", &user))
                p.hint { "Instructions, agents and paths for recurring work. A task can name a context that has paths, as in @store." }
                @if contexts.is_empty() {
                    div.context-empty.surface-list {
                        span.context-symbol { (shell::icon(listing::ICON_BRAIN)) }
                        h3 { "No project contexts yet" }
                        p.hint { "Create a context for work such as UI, rendering, or packaging." }
                        @if owner { (setup_button("context-new", "New context", Some(ICON_PLUS), true)) }
                    }
                } @else {
                    div.context-grid {
                        @for context in &contexts { (context_card(context, owner)) }
                    }
                }
                (shared_paths_form(&shared, owner))
                (approvers_section(&project.key, &approvers, &people, owner))
                @if owner { (context_setup(None, &agents, true, false, false)) }
                @for context in &contexts {
                    @let open = query.setup == Some(context.id);
                    (context_setup(Some(context), &agents, owner, open, open && query.tab.as_deref() == Some("agents")))
                }
                @if !legacy.is_empty() { (import_setup(&project.key, &legacy)) }
            }
        },
    ))))
}

/// The head every tab of the project's settings has.
pub(super) fn head(key: &str, tools: Markup) -> Markup {
    let summary = html! { "What belongs to " (key) " alone." };
    listing::head("Project settings", Some(summary), tools)
}

/// The tab bar of the project's settings, one address per tab. Agents may not
/// see webhooks, so they get no link to them.
pub(super) fn tabs(key: &str, current: &str, user: &User) -> Markup {
    let webhooks = user.role != Role::Agent;
    html! {
        nav.settings-tabs aria-label="Project settings sections" {
            a href={ "/p/" (key) "/settings/contexts" } aria-current=[(current == "contexts").then_some("page")] {
                "Contexts"
            }
            @if webhooks {
                a href={ "/p/" (key) "/settings/webhooks" } aria-current=[(current == "webhooks").then_some("page")] {
                    "Webhooks"
                }
            }
        }
    }
}

fn shared_paths_form(shared: &[String], owner: bool) -> Markup {
    html! {
        section.context-shared {
            h2 { "Shared paths" }
            p.hint { "Any context may change these, even while limited to its own paths." }
            @if owner {
                form.context-form data-form="shared-paths" {
                    label.field { "Paths, one per line"
                        textarea.textarea name="paths" rows="3" { (shared.join("\n")) }
                    }
                    p.field-msg role="alert" {}
                    button.btn type="submit" data-variant="outline" { "Save shared paths" }
                }
            } @else if shared.is_empty() {
                p.hint { "None." }
            } @else {
                p { (shared.join(", ")) }
            }
        }
    }
}

/// Who may approve, drop and confirm the project's sketches besides owners.
fn approvers_section(key: &str, approvers: &[Approver], people: &[User], owner: bool) -> Markup {
    let action = format!("/p/{key}/settings/approvers");
    html! {
        section.context-shared #approvers aria-labelledby="approvers-heading" {
            h2 #approvers-heading { "Approvers" }
            p.hint { "They may approve, drop and confirm sketches. Owners always can." }
            @if approvers.is_empty() {
                p.hint { "No approvers besides the owners." }
            } @else {
                ul.links-list {
                    @for approver in approvers {
                        li {
                            span { (approver.name) }
                            @if owner {
                                form method="post" action=(action) data-busy="Saving\u{2026}" {
                                    input type="hidden" name="request_id" value=(fresh_request_id());
                                    input type="hidden" name="user_id" value=(approver.user_id);
                                    input type="hidden" name="allowed" value="false";
                                    button.btn type="submit" data-variant="outline"
                                        aria-label={ "Remove approver " (approver.name) } { "Remove" }
                                }
                            }
                        }
                    }
                }
            }
            @if owner && !people.is_empty() {
                form.context-form method="post" action=(action) data-busy="Saving\u{2026}" {
                    input type="hidden" name="request_id" value=(fresh_request_id());
                    input type="hidden" name="allowed" value="true";
                    label.field { "Person"
                        select.select name="user_id" {
                            @for person in people { option value=(person.id) { (person.name) } }
                        }
                    }
                    button.btn type="submit" data-variant="outline" { "Add approver" }
                }
            }
        }
    }
}

#[derive(Deserialize)]
pub(super) struct ApproverForm {
    user_id: i64,
    allowed: bool,
    request_id: Option<String>,
}

/// `POST /p/{key}/settings/approvers`: the store keeps this to owners.
pub(super) async fn save_approver(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Form(form): Form<ApproverForm>,
) -> Result<Redirect, ApiError> {
    let (user_id, allowed) = (form.user_id, form.allowed);
    let fingerprint = serde_json::json!(["approver", key, user_id, allowed]).to_string();
    let at = key.clone();
    apply(
        &store,
        &principal,
        form.request_id.as_deref(),
        &[fingerprint.as_bytes()],
        move |tx| {
            ideas::set_approver(tx, now_millis(), &principal, &at, user_id, allowed).map(drop)
        },
    )
    .await?;
    Ok(Redirect::to(&format!(
        "/p/{key}/settings/contexts#approvers"
    )))
}

fn setup_button(id: &str, label: &str, icon: Option<&str>, primary: bool) -> Markup {
    html! {
        button.btn type="button" data-variant=(if primary { "primary" } else { "outline" })
            data-action="open-dialog" data-dialog=(id) aria-haspopup="dialog" aria-controls=(id) {
            @if let Some(icon) = icon { (shell::icon(icon)) }
            (label)
        }
    }
}

fn context_card(context: &ProjectContext, owner: bool) -> Markup {
    let dialog = format!("context-setup-{}", context.id);
    html! {
        article.context-tile.surface-card id={ "context-" (context.id) } {
            header {
                span.context-symbol { (shell::icon(listing::ICON_BRAIN)) }
                div {
                    h3 { (context.name) }
                    @if context.archived { span.badge data-variant="outline" { "Archived" } }
                }
            }
            @if context.instructions.trim().is_empty() {
                p.hint { "No instructions yet" }
            } @else {
                p.context-excerpt { (context.instructions.trim()) }
            }
            @if !context.paths.is_empty() {
                p.hint {
                    @for path in &context.paths {
                        span.badge data-variant="secondary" { code { (path) } }
                        " "
                    }
                }
            }
            footer {
                span.context-linked.meta {
                    (shell::icon(ICON_AGENTS))
                    (listing::count(context.agents.len(), "linked agent", "linked agents"))
                }
                (setup_button(&dialog, if owner { "Configure" } else { "Open" }, None, false))
            }
        }
    }
}

fn context_setup(
    context: Option<&ProjectContext>,
    agents: &[AgentOption],
    owner: bool,
    open: bool,
    show_agents: bool,
) -> Markup {
    let id = context.map_or_else(
        || "context-new".to_string(),
        |context| format!("context-setup-{}", context.id),
    );
    let title = context.map_or("New context", |context| context.name.as_str());
    listing::dialog(
        &id,
        open,
        html! {
            div.context-dialog {
                (listing::dialog_parts(&id, title, if context.is_some() { "Set instructions and choose which agents use this context." } else { "Add instructions first, then link agents." }, html! {
                    @if let Some(context) = context {
                        div.tabs.context-tabs {
                            nav role="tablist" aria-label="Context setup" aria-orientation="horizontal" {
                                button type="button" role="tab" id={ (id) "-instructions-tab" } aria-controls={ (id) "-instructions" }
                                aria-selected=((!show_agents).to_string()) tabindex=(if show_agents { -1 } else { 0 })
                                autofocus[!show_agents] { "Instructions" }
                                button type="button" role="tab" id={ (id) "-agents-tab" } aria-controls={ (id) "-agents" }
                                aria-selected=(show_agents.to_string()) tabindex=(if show_agents { 0 } else { -1 })
                                autofocus[show_agents] { "Linked agents" }
                            }
                            div role="tabpanel" id={ (id) "-instructions" } aria-labelledby={ (id) "-instructions-tab" } hidden[show_agents] {
                                @if owner { (context_form(Some(context))) }
                                @else {
                                    section {
                                        @if context.instructions.is_empty() { p.hint { "No instructions yet." } }
                                        @else { pre.context-instructions { (context.instructions) } }
                                        @if !context.paths.is_empty() { p.hint { "Paths: " (context.paths.join(", ")) } }
                                    }
                                }
                            }
                            div role="tabpanel" id={ (id) "-agents" } aria-labelledby={ (id) "-agents-tab" } hidden[!show_agents] {
                                (linked_agents(context, agents, owner && !context.archived))
                            }
                        }
                    } @else {
                        (context_form(None))
                    }
                }))
            }
        },
    )
}

fn linked_agents(context: &ProjectContext, agents: &[AgentOption], editable: bool) -> Markup {
    let candidates: Vec<_> = agents
        .iter()
        .filter(|agent| {
            agent.enabled && !context.agents.iter().any(|link| link.agent_id == agent.id)
        })
        .collect();
    html! {
        section.context-agent-panel {
            @if context.archived { p.hint { "Restore this context to edit its agent links." } }
            @if context.agents.is_empty() { p.hint { "No agents linked yet." } }
            @for link in &context.agents {
                @if editable {
                    details.context-agent-row {
                        summary { (shell::icon(ICON_AGENTS)) strong { (link.name) } (link_summary(link)) }
                        @if let Some(agent) = agents.iter().find(|agent| agent.id == link.agent_id) {
                            (link_form(context.id, agent, Some(link)))
                        } @else {
                            form.context-form data-form="project-context-link" data-context-id=(context.id) data-agent-id=(link.agent_id) {
                                p.hint { "This agent no longer has access to the project." }
                                p.field-msg role="alert" {}
                                button.btn type="submit" data-variant="outline" value="unlink" { "Unlink" }
                            }
                        }
                    }
                } @else {
                    p.context-agent-row { strong { (link.name) } (link_summary(link)) }
                }
            }
            @if editable && !candidates.is_empty() {
                div.context-add-agent {
                    label.field { "Add a linked agent"
                        select.select data-context-agent-picker {
                            option value="" { "Choose an agent" }
                            @for agent in &candidates { option value=(agent.id) { (agent.name) } }
                        }
                    }
                    @for agent in &candidates {
                        div data-context-agent-option=(agent.id) hidden { (link_form(context.id, agent, None)) }
                    }
                }
            }
        }
    }
}

fn import_setup(key: &str, legacy: &[LegacySource]) -> Markup {
    listing::dialog(
        "context-import",
        false,
        html! {
            div.context-dialog {
                (listing::dialog_parts("context-import", "Import legacy contexts", "Copy approved instructions and review the suggested issue tags.", html! {
                    section.context-agent-panel {
                        @for source in legacy {
                            details.context-agent-row {
                                summary { strong { (source.name) } span.meta { (source.agent_name) } }
                                form.context-form data-form="project-context-import" data-source-id=(source.id) {
                                    label.field { "Project context name" input.input name="name" required maxlength="100" value=(source.name); }
                                    @if !source.suggestions.is_empty() {
                                        fieldset {
                                            legend { "Suggested issue tags" }
                                            @for suggestion in &source.suggestions {
                                                label { input type="checkbox" name="issue" value=(suggestion.number);
                                                    " " (key) "-" (suggestion.number) " " (suggestion.title) }
                                            }
                                        }
                                    }
                                    p.field-msg role="alert" {}
                                    button.btn type="submit" data-variant="primary" { "Import context" }
                                }
                            }
                        }
                    }
                }))
            }
        },
    )
}

fn context_form(context: Option<&ProjectContext>) -> Markup {
    html! {
        form.context-form data-form="project-context" data-context-id=[context.map(|context| context.id)] {
            section {
                label.field { "Name" input.input name="name" required maxlength="100" placeholder="e.g. UI" value=[context.map(|context| &context.name)]; }
                label.field { "Instructions" textarea.textarea name="instructions" rows="7" maxlength="20000"
                    placeholder="What should linked agents know about this work?" {
                    @if let Some(context) = context { (context.instructions) }
                } }
                label.field { "Paths, one per line" textarea.textarea name="paths" rows="3"
                    placeholder="Folders or files every task in this context touches" {
                    @if let Some(context) = context { (context.paths.join("\n")) }
                } }
                label.context-archive {
                    input type="checkbox" name="limit_paths" checked[context.is_none_or(|context| context.limit_paths)];
                    " Limit changes to these paths"
                }
                @if let Some(context) = context {
                    label.context-archive { input type="checkbox" name="archived" checked[context.archived]; " Archive context" }
                }
                p.field-msg role="alert" {}
            }
            footer {
                (listing::cancel())
                button.btn type="submit" data-variant="primary" { @if context.is_some() { "Save instructions" } @else { "Create and continue" } }
            }
        }
    }
}

fn link_summary(link: &ContextAgent) -> Markup {
    html! {
        @if let Some(model) = &link.model { span.badge data-variant="secondary" { (model) } }
        @if let Some(effort) = &link.effort { span.badge data-variant="secondary" { (effort) " effort" } }
    }
}

fn link_form(context: i64, agent: &AgentOption, existing: Option<&ContextAgent>) -> Markup {
    let levels: &[&str] = match agent.provider {
        Some(Provider::Claude) => &["low", "medium", "high", "max"],
        Some(Provider::Codex) => &["minimal", "low", "medium", "high", "xhigh"],
        None => &[],
    };
    html! {
        form.context-form data-form="project-context-link" data-context-id=(context) data-agent-id=(agent.id) {
            @if agent.provider.is_some() {
                label.field { "Model" input.input name="model" maxlength=(agents::MAX_MODEL_CHARS) placeholder="Agent default"
                    value=[existing.and_then(|link| link.model.as_deref())]; }
                label.field { "Effort" select.select name="effort" {
                    option value="" { "Agent default" }
                    @for level in levels {
                        option value=(level) selected[existing.and_then(|link| link.effort.as_deref()) == Some(*level)] { (level) }
                    }
                } }
            }
            p.field-msg role="alert" {}
            div.context-link-actions {
                @if existing.is_some() {
                    button.btn type="submit" data-variant="outline" value="unlink" { "Unlink" }
                }
                button.btn type="submit" data-variant="primary" { @if existing.is_some() { "Save link" } @else { "Link agent" } }
            }
        }
    }
}
