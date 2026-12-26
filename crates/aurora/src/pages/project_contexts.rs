//! The contexts of a project in its settings window: the list with the shared
//! paths, one context with the agents that use it, and a new one. The script
//! sends the changes to the REST API.

use aurora_store::agents;
use aurora_store::auth::Principal;
use aurora_store::project_contexts::{self, ContextAgent, LegacySource, ProjectContext, Provider};
use aurora_store::projects;
use aurora_store::rusqlite::Connection;
use aurora_store::{Rejection, Store, StoreError};
use axum::Extension;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use serde::Deserialize;

use super::PageResult;
use super::project_settings::{self, Save, Shown};
use super::project_settings_view::{block, head, quiet, row_arrow, row_link, sub_head};
use super::{listing, shell};

#[derive(Deserialize)]
pub(super) struct SetupQuery {
    setup: Option<i64>,
}

struct AgentOption {
    id: i64,
    name: String,
    provider: Option<Provider>,
    enabled: bool,
}

/// Which part of the contexts is asked for.
enum Part {
    List,
    New,
    One(i64),
}

/// `GET /p/{key}/settings/contexts`. `?setup=<id>` is how older links name one
/// context.
pub(super) async fn page(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    headers: HeaderMap,
    Path(key): Path<String>,
    Query(query): Query<SetupQuery>,
) -> PageResult {
    if let Some(id) = query.setup {
        return Ok(Redirect::to(&address(&key, id)).into_response());
    }
    draw(store, actor, headers, key, Part::List).await
}

/// `GET /p/{key}/settings/contexts/{id}`.
pub(super) async fn one(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    headers: HeaderMap,
    Path((key, id)): Path<(String, i64)>,
) -> PageResult {
    draw(store, actor, headers, key, Part::One(id)).await
}

/// `GET /p/{key}/settings/contexts/new`.
pub(super) async fn new(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> PageResult {
    draw(store, actor, headers, key, Part::New).await
}

pub(super) fn address(key: &str, id: i64) -> String {
    format!("/p/{key}/settings/contexts/{id}")
}

async fn draw(
    store: Store,
    actor: Principal,
    headers: HeaderMap,
    key: String,
    part: Part,
) -> Result<Response, super::PageError> {
    let at = key.clone();
    let window = store
        .read(move |conn| {
            let shown = load(conn, &actor, &at, &part)?;
            project_settings::window(conn, &actor, &at, &shown)
        })
        .await?;
    Ok(project_settings::respond(&store, actor, key, &headers, StatusCode::OK, window).await?)
}

fn load(conn: &Connection, actor: &Principal, key: &str, part: &Part) -> Result<Shown, StoreError> {
    let owner = project_contexts::can_manage(actor);
    let project = projects::get_project(conn, key)?;
    let missing = || StoreError::from(Rejection::NotFound("context".into()));
    let base = format!("/p/{key}/settings/contexts");
    let (address, body, save) = match part {
        Part::List => {
            let contexts = project_contexts::list(conn, key)?;
            let legacy = if owner {
                project_contexts::legacy_sources(conn, key, actor)?
            } else {
                Vec::new()
            };
            let shared = aurora_store::write_limit::shared_paths(conn, project.id)?;
            let body = list(key, &contexts, &legacy, &shared, owner);
            (base, body, owner.then_some(Save::Changes))
        }
        Part::New => {
            if !owner {
                return Err(missing());
            }
            let body = html! {
                (sub_head(&base, "Contexts", "New context", html! { "Instructions first; link agents after." }))
                (context_form(None))
            };
            (
                format!("{base}/new"),
                body,
                Some(Save::New("Create context")),
            )
        }
        Part::One(id) => {
            let context = project_contexts::list(conn, key)?
                .into_iter()
                .find(|context| context.id == *id)
                .ok_or_else(missing)?;
            let issues = projects::issue_counts(conn, project.id)?
                .contexts
                .get(id)
                .copied()
                .unwrap_or(0);
            let agents = if owner {
                agent_options(conn, actor, key)?
            } else {
                Vec::new()
            };
            let body = context_body(&base, &context, issues, &agents, owner);
            (address(key, *id), body, owner.then_some(Save::Changes))
        }
    };
    Ok(Shown {
        section: "contexts",
        address,
        body,
        save,
    })
}

/// The agents that work in this project.
fn agent_options(
    conn: &Connection,
    actor: &Principal,
    key: &str,
) -> Result<Vec<AgentOption>, StoreError> {
    Ok(agents::list_agents(conn, actor)?
        .into_iter()
        .filter(|agent| agent.projects.iter().any(|project| project == key))
        .map(|agent| AgentOption {
            id: agent.id,
            name: agent.name,
            enabled: agent.enabled,
            provider: agent
                .private
                .as_ref()
                .and_then(|settings| project_contexts::provider(&settings.command)),
        })
        .collect())
}

fn path_badges(paths: &[String]) -> Markup {
    html! {
        @for path in paths { span.badge.mono data-variant="outline" { (path) } }
    }
}

fn list(
    key: &str,
    contexts: &[ProjectContext],
    legacy: &[LegacySource],
    shared: &[String],
    owner: bool,
) -> Markup {
    let new = |size: &str| {
        html! {
            a.btn data-variant="primary" data-size=(size) href={ "/p/" (key) "/settings/contexts/new" } {
                (shell::icon(listing::ICON_PLUS)) "New context"
            }
        }
    };
    html! {
        (head(key, "Contexts", "What an agent should know about one part of the project. A card can name one that has paths, as in @store.", html! {
            div.window-tools {
                @if !legacy.is_empty() {
                    button.btn type="button" data-variant="outline" data-size="sm" data-action="open-dialog"
                        data-dialog="context-import" { "Import" }
                }
                @if owner && !contexts.is_empty() { (new("sm")) }
            }
        }))
        @if contexts.is_empty() {
            (quiet(listing::ICON_BRAIN, "No contexts yet",
                "A context holds instructions and folders for one kind of work. Give it to a card and its agent gets them.",
                html! { @if owner { (new("sm")) } }))
        } @else {
            ul.window-rows.rows-contexts {
                @for context in contexts {
                    li {
                        (listing::tile(if context.archived { 6 } else { listing::hue(context.id) }, listing::ICON_BRAIN))
                        div {
                            span.row-name {
                                (row_link(&address(key, context.id), &context.name))
                                @if context.archived { " " span.badge data-variant="outline" { "Archived" } }
                            }
                            span.meta.row-line {
                                @if !context.owns.is_empty() { (context.owns) }
                                @else if context.instructions.trim().is_empty() { "No instructions yet" }
                                @else { (context.instructions.trim()) }
                            }
                        }
                        span.window-badges.wide-only { (path_badges(&context.paths)) }
                        span.meta.wide-only { (listing::count(context.agents.len(), "agent", "agents")) }
                        (row_arrow())
                    }
                }
            }
        }
        @if owner {
            form.window-form #window-form data-form="shared-paths" data-keep {
                (block("Shared paths", "Any context may change these, even while limited to its own paths.", html! {
                    textarea.textarea.mono #shared-paths name="paths" rows="3" spellcheck="false"
                        aria-label="Shared paths, one per line" placeholder="One path per line" { (shared.join("\n")) }
                }))
            }
            @if !legacy.is_empty() { (import_dialog(key, legacy)) }
        } @else {
            (block("Shared paths", "Any context may change these, even while limited to its own paths.", html! {
                @if shared.is_empty() { p.meta { "None." } }
                @else { div.window-badges { (path_badges(shared)) } }
            }))
        }
    }
}

fn context_body(
    base: &str,
    context: &ProjectContext,
    issues: i64,
    agents: &[AgentOption],
    owner: bool,
) -> Markup {
    let about = html! {
        @if context.agents.is_empty() && issues == 0 {
            "Not used yet."
        } @else {
            "Used by " (listing::count(context.agents.len(), "agent", "agents"))
            " and " (issues) @if issues == 1 { " card." } @else { " cards." }
        }
        @if context.archived { " Archived: no new card can use it." }
    };
    html! {
        (sub_head(base, "Contexts", &context.name, about))
        @if owner {
            (context_form(Some(context)))
        } @else {
            (block("Owns", "What this context is responsible for.", html! {
                @if context.owns.is_empty() { p.meta { "Not said yet." } }
                @else { p.window-text { (context.owns) } }
            }))
            (block("Instructions", "What its agents are told.", html! {
                @if context.instructions.trim().is_empty() { p.meta { "None yet." } }
                @else { p.window-text { (context.instructions) } }
            }))
            (block("Paths", if context.limit_paths { "Its agents may change only these." } else { "The part of the project it is about." }, html! {
                @if context.paths.is_empty() { p.meta { "None." } }
                @else { div.window-badges { (path_badges(&context.paths)) } }
            }))
        }
        (linked_agents(context, agents, owner && !context.archived))
        @if owner {
            (block(
                if context.archived { "Restore" } else { "Archive" },
                if context.archived { "Cards can use it again." } else { "No new card can use it. Cards that have it keep it." },
                html! {
                    div {
                        button.btn type="submit" form="window-form" data-variant="outline" data-size="sm"
                            value=(if context.archived { "restore" } else { "archive" }) {
                            @if context.archived { "Restore context" } @else { "Archive context" }
                        }
                    }
                },
            ))
        }
    }
}

fn context_form(context: Option<&ProjectContext>) -> Markup {
    html! {
        form.window-form #window-form data-form="project-context" data-keep
            data-context-id=[context.map(|context| context.id)] data-archived[context.is_some_and(|c| c.archived)] {
            div.field {
                label.label for="context-name" { "Name" }
                input.input #context-name name="name" required maxlength="100" placeholder="e.g. UI"
                    autocomplete="off" value=[context.map(|context| &context.name)];
            }
            div.field {
                label.label for="context-owns" { "Owns" }
                input.input #context-owns name="owns" maxlength=(project_contexts::MAX_OWNS_CHARS)
                    placeholder="e.g. all calculations" autocomplete="off"
                    value=[context.map(|context| &context.owns)];
                p.meta { "One line. Agents of the other contexts are told it too." }
            }
            div.field {
                label.label for="context-instructions" { "Instructions" }
                textarea.textarea #context-instructions name="instructions" rows="7" maxlength="20000"
                    placeholder="What should agents know about this work?" {
                    @if let Some(context) = context { (context.instructions) }
                }
            }
            div.field {
                label.label for="context-paths" { "Paths, one per line" }
                textarea.textarea.mono #context-paths name="paths" rows="3" spellcheck="false"
                    placeholder="Folders or files every card in this context touches" {
                    @if let Some(context) = context { (context.paths.join("\n")) }
                }
            }
            label.window-check {
                input.input #context-limit type="checkbox" role="switch" name="limit_paths"
                    checked[context.is_none_or(|context| context.limit_paths)];
                "Agents may change only these paths"
            }
        }
    }
}

fn linked_agents(context: &ProjectContext, agents: &[AgentOption], editable: bool) -> Markup {
    let free: Vec<_> = agents
        .iter()
        .filter(|agent| {
            agent.enabled && !context.agents.iter().any(|link| link.agent_id == agent.id)
        })
        .collect();
    let body = html! {
        @if context.agents.is_empty() {
            p.meta { "No agents linked yet." }
        } @else {
            ul.window-rows.rows-agents {
                @for link in &context.agents { (agent_row(context, link, agents, editable)) }
            }
        }
        @if context.archived {
            p.meta { "Restore the context to change its agents." }
        } @else if editable && !free.is_empty() {
            div {
                button.btn type="button" data-variant="outline" data-size="sm" data-action="open-dialog"
                    data-dialog="context-link-new" { (shell::icon(listing::ICON_PLUS)) "Link an agent" }
            }
            (link_dialog("context-link-new", "Link an agent", html! {
                div.context-add-agent {
                    div.field {
                        label.label for="context-agent" { "Agent" }
                        select.select #context-agent data-context-agent-picker {
                            @for agent in &free { option value=(agent.id) { (agent.name) } }
                        }
                    }
                    @for (n, agent) in free.iter().enumerate() {
                        div data-context-agent-option=(agent.id) hidden[n > 0] { (link_form(context.id, agent, None)) }
                    }
                }
            }))
        }
    };
    block(
        "Agents",
        "Their model and effort for this context; empty uses the agent's own.",
        body,
    )
}

fn agent_row(
    context: &ProjectContext,
    link: &ContextAgent,
    agents: &[AgentOption],
    editable: bool,
) -> Markup {
    let dialog = format!("context-link-{}", link.agent_id);
    let agent = agents.iter().find(|agent| agent.id == link.agent_id);
    let tunable = agent.filter(|agent| agent.provider.is_some());
    html! {
        li {
            (listing::tile(listing::hue(link.agent_id), listing::ICON_BOT))
            div {
                span.row-name { (link.name) }
                @if editable && agent.is_none() { span.meta { "No longer has access to the project" } }
            }
            span.meta.wide-only { (link.model.as_deref().unwrap_or("its own model")) }
            span.meta.wide-only {
                @if let Some(effort) = &link.effort { (effort) " effort" } @else { "its own effort" }
            }
            @if editable {
                (listing::menu(&format!("agent-menu-{}", link.agent_id), &link.name, html! {
                    @if tunable.is_some() {
                        button type="button" role="menuitem" data-action="open-dialog" data-dialog=(dialog) {
                            (shell::icon(listing::ICON_EDIT)) "Model and effort"
                        }
                        hr role="separator";
                    }
                    button type="button" role="menuitem" data-action="unlink-context-agent"
                        data-context-id=(context.id) data-agent-id=(link.agent_id) {
                        (shell::icon(listing::ICON_CLOSE)) "Unlink"
                    }
                }))
            } @else {
                span {}
            }
            @if let Some(agent) = tunable.filter(|_| editable) {
                (link_dialog(&dialog, &link.name, link_form(context.id, agent, Some(link))))
            }
        }
    }
}

fn link_dialog(id: &str, title: &str, body: Markup) -> Markup {
    listing::dialog(
        id,
        false,
        html! {
            div {
                (listing::dialog_parts(id, title, "Empty uses the agent's own model and effort.", html! {
                    section { (body) }
                }))
            }
        },
    )
}

fn link_form(context: i64, agent: &AgentOption, existing: Option<&ContextAgent>) -> Markup {
    let levels: &[&str] = match agent.provider {
        Some(Provider::Claude) => &["low", "medium", "high", "max"],
        Some(Provider::Codex) => &["minimal", "low", "medium", "high", "xhigh"],
        None => &[],
    };
    let id = |field: &str| format!("link-{}-{field}", agent.id);
    html! {
        form.link-form data-form="project-context-link" data-context-id=(context) data-agent-id=(agent.id) {
            @if agent.provider.is_some() {
                div.field {
                    label.label for=(id("model")) { "Model" }
                    input.input #(id("model")) name="model" maxlength=(agents::MAX_MODEL_CHARS) placeholder="Agent default"
                        value=[existing.and_then(|link| link.model.as_deref())];
                }
                div.field {
                    label.label for=(id("effort")) { "Effort" }
                    select.select #(id("effort")) name="effort" {
                        option value="" { "Agent default" }
                        @for level in levels {
                            option value=(level) selected[existing.and_then(|link| link.effort.as_deref()) == Some(*level)] { (level) }
                        }
                    }
                }
            }
            p.field-msg role="alert" {}
            footer {
                (listing::cancel())
                button.btn type="submit" data-variant="primary" {
                    @if existing.is_some() { "Save" } @else { "Link agent" }
                }
            }
        }
    }
}

fn import_dialog(key: &str, legacy: &[LegacySource]) -> Markup {
    listing::dialog(
        "context-import",
        false,
        html! {
            div {
                (listing::dialog_parts("context-import", "Import from an agent", "Copies instructions an agent already has and suggests the cards they fit.", html! {
                    section {
                        @for source in legacy {
                            details.context-source {
                                summary { strong { (source.name) } " " span.meta { (source.agent_name) } }
                                form.link-form data-form="project-context-import" data-source-id=(source.id) {
                                    div.field {
                                        label.label for={ "import-" (source.id) } { "Name" }
                                        input.input id={ "import-" (source.id) } name="name" required maxlength="100" value=(source.name);
                                    }
                                    @if !source.suggestions.is_empty() {
                                        fieldset {
                                            legend { "Cards to give it to" }
                                            @for suggestion in &source.suggestions {
                                                label { input type="checkbox" name="issue" value=(suggestion.number);
                                                    " " (key) "-" (suggestion.number) " " (suggestion.title) }
                                            }
                                        }
                                    }
                                    p.field-msg role="alert" {}
                                    footer { button.btn type="submit" data-variant="primary" { "Import context" } }
                                }
                            }
                        }
                    }
                }))
            }
        },
    )
}
