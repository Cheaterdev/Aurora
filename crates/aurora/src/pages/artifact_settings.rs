//! The Artifacts tab of the Settings page: the size limits, each project's
//! retention, the dry run and "free space now". The rules live in
//! `aurora_store::artifacts` and `aurora_store::artifact_retention`.

use aurora_store::artifact_retention::{self, RetentionChange, RetentionStatus};
use aurora_store::artifacts::{
    self, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_PROJECT_BYTES, SettingsChange, StorageSettings,
};
use aurora_store::auth::Principal;
use aurora_store::{Store, StoreError, now_millis, projects, thread_retention};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect};
use axum::{Extension, Form};
use maud::{Markup, html};
use serde::Deserialize;

use super::contexts::{apply, fresh_request_id};
use super::forms::flash;
use super::settings::PageData;
use super::settings_parts::{card, quiet};
use super::{PageResult, html_response, listing, shell};
use crate::routes::ApiError;

const MIB: f64 = 1024.0 * 1024.0;
/// Most revisions the dry run lists by name; the totals count them all.
const LISTED: usize = 50;

pub struct ProjectRow {
    pub key: String,
    pub name: String,
    pub status: RetentionStatus,
}

pub struct ArtifactsTab {
    pub storage: StorageSettings,
    pub projects: Vec<ProjectRow>,
    pub thread_keep_days: Option<u32>,
    pub notice: Option<&'static str>,
    pub error: Option<String>,
}

pub(super) async fn load(store: &Store, done: Option<&str>) -> Result<ArtifactsTab, StoreError> {
    let notice = match done {
        Some("saved") => {
            Some("Saved. Nothing is removed until the next upload or \"Free space now\".")
        }
        Some("freed") => Some("The listed files were removed."),
        Some("threads") => Some("Saved. Old threads are removed within the hour."),
        _ => None,
    };
    let db = store.path().to_path_buf();
    store
        .read(move |c| {
            let mut rows = Vec::new();
            for project in projects::list_projects(c)? {
                rows.push(ProjectRow {
                    status: artifact_retention::status(c, &project.key)?,
                    key: project.key,
                    name: project.name,
                });
            }
            Ok(ArtifactsTab {
                storage: artifacts::storage_settings(c, &db)?,
                projects: rows,
                thread_keep_days: thread_retention::keep_days(c)?,
                notice,
                error: None,
            })
        })
        .await
}

/// A size in MiB as typed: empty is `0`, which stands for the default.
fn bytes_of(text: &str) -> Result<i64, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(0);
    }
    match text.parse::<f64>() {
        // The store checks the upper bound; `as` saturates above it.
        Ok(mib) if mib > 0.0 && mib.is_finite() => Ok(((mib * MIB).round() as i64).max(1)),
        _ => Err("A size is a number of MiB above 0, or empty.".into()),
    }
}

fn count_of(text: &str) -> Result<i64, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(0);
    }
    match text.parse::<i64>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => Err("The number of revisions is a whole number from 1, or empty.".into()),
    }
}

async fn finish(
    store: &Store,
    principal: Principal,
    result: Result<(), (StatusCode, String)>,
    done: &str,
) -> PageResult {
    let (status, message) = match result {
        Ok(()) => {
            return Ok(Redirect::to(&format!("/settings/artifacts?done={done}")).into_response());
        }
        Err(refused) => refused,
    };
    let mut data =
        super::settings::load(store, principal, "artifacts", Default::default(), None).await?;
    if let Some(tab) = data.artifacts.as_mut() {
        tab.error = Some(message);
    }
    Ok(html_response(status, super::settings_view::page(&data)))
}

fn refusal(err: ApiError) -> (StatusCode, String) {
    (err.status(), err.message().to_string())
}

#[derive(Deserialize)]
pub(super) struct LimitsForm {
    #[serde(default)]
    max_file_mib: String,
    #[serde(default)]
    max_project_mib: String,
    #[serde(default)]
    request_id: String,
}

pub(super) async fn save_limits(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<LimitsForm>,
) -> PageResult {
    if !principal.is_owner() {
        return Ok(super::settings::denied(&store, principal).await);
    }
    let parsed =
        bytes_of(&form.max_file_mib).and_then(|file| Ok((file, bytes_of(&form.max_project_mib)?)));
    let result = match parsed {
        Err(message) => Err((StatusCode::UNPROCESSABLE_ENTITY, message)),
        Ok((file, project)) => {
            let db = store.path().to_path_buf();
            let change = SettingsChange {
                max_file_bytes: Some(file),
                max_project_bytes: Some(project),
                ..SettingsChange::default()
            };
            apply(
                &store,
                &principal,
                Some(&form.request_id),
                &[
                    b"artifact-limits",
                    form.max_file_mib.as_bytes(),
                    form.max_project_mib.as_bytes(),
                ],
                move |tx| {
                    artifacts::change_settings(tx, now_millis(), &principal, &db, &change).map(drop)
                },
            )
            .await
            .map_err(refusal)
        }
    };
    finish(&store, principal, result, "saved").await
}

#[derive(Deserialize)]
pub(super) struct ProjectForm {
    project: String,
    #[serde(default)]
    max_total_mib: String,
    #[serde(default)]
    max_revisions: String,
    #[serde(default)]
    request_id: String,
}

pub(super) async fn save_project(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<ProjectForm>,
) -> PageResult {
    if !principal.is_owner() {
        return Ok(super::settings::denied(&store, principal).await);
    }
    let parsed =
        bytes_of(&form.max_total_mib).and_then(|bytes| Ok((bytes, count_of(&form.max_revisions)?)));
    let result = match parsed {
        Err(message) => Err((StatusCode::UNPROCESSABLE_ENTITY, message)),
        Ok((bytes, revisions)) => {
            let key = form.project.clone();
            let change = RetentionChange {
                max_total_bytes: Some(bytes),
                max_revisions: Some(revisions),
            };
            apply(
                &store,
                &principal,
                Some(&form.request_id),
                &[
                    b"artifact-retention",
                    form.project.as_bytes(),
                    form.max_total_mib.as_bytes(),
                    form.max_revisions.as_bytes(),
                ],
                move |tx| {
                    artifact_retention::change(tx, now_millis(), &principal, &key, &change)
                        .map(drop)
                },
            )
            .await
            .map_err(refusal)
        }
    };
    finish(&store, principal, result, "saved").await
}

#[derive(Deserialize)]
pub(super) struct ThreadsForm {
    #[serde(default)]
    keep_days: String,
    #[serde(default)]
    request_id: String,
}

pub(super) async fn save_threads(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<ThreadsForm>,
) -> PageResult {
    if !principal.is_owner() {
        return Ok(super::settings::denied(&store, principal).await);
    }
    let days = form.keep_days.clone();
    let result = apply(
        &store,
        &principal,
        Some(&form.request_id),
        &[b"thread-keep-days", form.keep_days.as_bytes()],
        move |tx| thread_retention::set_keep_days(tx, now_millis(), &principal, Some(&days)),
    )
    .await
    .map_err(refusal);
    finish(&store, principal, result, "threads").await
}

fn threads_form(keep_days: Option<u32>) -> Markup {
    let value = keep_days.map(|n| n.to_string()).unwrap_or_default();
    html! {
        form method="post" action="/settings/artifacts/threads" data-busy="Saving\u{2026}" {
            input type="hidden" name="request_id" value=(fresh_request_id());
            (card("thread-keep-heading", "Agent threads", None,
                "The saved sessions agents continue on a card", html! {}, html! {
                section {
                    div.field {
                        label.label for="thread-keep-days" { "Keep after a card is closed" }
                        div.input-group {
                            input id="thread-keep-days" type="text" name="keep_days" value=(value)
                                inputmode="numeric" autocomplete="off" placeholder="For ever"
                                aria-describedby="thread-keep-days-hint";
                            span data-align="inline-end" { "days" }
                        }
                        p.hint id="thread-keep-days-hint" {
                            "Empty keeps them for ever. An open card keeps its threads."
                        }
                    }
                }
                footer { button.btn type="submit" { "Save" } }
            }))
        }
    }
}

#[derive(Deserialize)]
pub(super) struct FreeForm {
    project: String,
    #[serde(default)]
    request_id: String,
}

pub(super) async fn free_now(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<FreeForm>,
) -> PageResult {
    if !principal.is_owner() {
        return Ok(super::settings::denied(&store, principal).await);
    }
    let key = form.project.clone();
    let result = apply(
        &store,
        &principal,
        Some(&form.request_id),
        &[b"artifact-free", form.project.as_bytes()],
        move |tx| artifact_retention::free_now(tx, now_millis(), &principal, &key).map(drop),
    )
    .await
    .map_err(refusal);
    crate::artifacts::sweep(&store).await;
    finish(&store, principal, result, "freed").await
}

fn mib(bytes: i64) -> String {
    format!("{}", bytes as f64 / MIB)
}

/// "18.2 MiB", "1 GiB": one decimal at most, for reading.
fn shown(bytes: i64) -> String {
    let mib = bytes as f64 / MIB;
    let (value, unit) = if mib >= 1024.0 {
        (mib / 1024.0, "GiB")
    } else {
        (mib, "MiB")
    };
    let text = format!("{value:.1}");
    if bytes > 0 && text == "0.0" {
        return format!("under 0.1 {unit}");
    }
    format!("{} {unit}", text.trim_end_matches(".0"))
}

/// A size in MiB; empty uses `default`.
fn size_field(id: &str, name: &str, label: &str, value: &str, default: i64) -> Markup {
    html! {
        div.field {
            label.label for=(id) { (label) }
            div.input-group {
                input id=(id) type="text" name=(name) value=(value) inputmode="decimal"
                    autocomplete="off" placeholder=(mib(default)) aria-describedby={ (id) "-hint" };
                span data-align="inline-end" { "MiB" }
            }
            p.hint id={ (id) "-hint" } { "Empty uses the default, " (shown(default)) }
        }
    }
}

fn limits_form(storage: &StorageSettings) -> Markup {
    let own = |bytes: i64, default: i64| {
        if bytes == default {
            String::new()
        } else {
            mib(bytes)
        }
    };
    html! {
        form method="post" action="/settings/artifacts/limits" data-busy="Saving\u{2026}" {
            input type="hidden" name="request_id" value=(fresh_request_id());
            (card("artifact-limits-heading", "Size limits", None,
                "What an agent may upload; files are kept next to the database", html! {}, html! {
                section {
                    div.set-pair {
                        (size_field("artifact-max-file", "max_file_mib", "Largest file",
                            &own(storage.max_file_bytes, DEFAULT_MAX_FILE_BYTES), DEFAULT_MAX_FILE_BYTES))
                        (size_field("artifact-max-project", "max_project_mib", "Largest total per project",
                            &own(storage.max_project_bytes, DEFAULT_MAX_PROJECT_BYTES),
                            DEFAULT_MAX_PROJECT_BYTES))
                    }
                    p.hint { "Files are kept in " code { (storage.dir) } }
                }
                footer { button.btn type="submit" { "Save" } }
            }))
        }
    }
}

fn revisions_kept(row: &ProjectRow) -> String {
    match row.status.settings.max_revisions {
        None => "keeps every revision".into(),
        Some(1) => "keeps 1 revision".into(),
        Some(n) => format!("keeps {n} revisions"),
    }
}

fn files(n: usize) -> String {
    listing::count(n, "file", "files")
}

/// How full a project is, of 100 units.
fn meter(used: i64, max: i64) -> Markup {
    let part = if max > 0 {
        (used as f64 / max as f64 * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };
    html! {
        svg.dash-meter viewBox="0 0 100 6" preserveAspectRatio="none" aria-hidden="true" {
            rect.dash-track width="100" height="6" {}
            rect class=(if part >= 75.0 { "set-full" } else { "dash-ok" }) width=(format!("{part:.1}")) height="6" {}
        }
    }
}

fn project_row(row: &ProjectRow, server_max: i64) -> Markup {
    let status = &row.status;
    let dialog = format!("retention-{}", row.key);
    let removable = status.would_remove.len();
    html! {
        li data-project=(row.key) {
            span.val-chip.mono { (row.key) }
            div.val-what {
                button.val-open type="button" data-action="open-dialog" data-dialog=(dialog)
                    aria-controls=(dialog) { (row.name) }
            }
            div.set-space {
                (meter(status.used_bytes, status.max_total_bytes))
                span.val-fact { (shown(status.used_bytes)) " of " (shown(status.max_total_bytes)) }
            }
            span.val-fact.val-wide { (revisions_kept(row)) }
            @if removable > 0 {
                span.val-fact data-warn { (files(removable)) " can go" }
            } @else {
                span.val-fact.val-wide { "nothing to remove" }
            }
            (retention_dialog(row, server_max, &dialog))
            @if removable > 0 { (free_dialog(row)) }
        }
    }
}

fn retention_dialog(row: &ProjectRow, server_max: i64, id: &str) -> Markup {
    let status = &row.status;
    let key = row.key.as_str();
    let total = status.settings.max_total_bytes.map(mib).unwrap_or_default();
    let revisions = status
        .settings
        .max_revisions
        .map(|n| n.to_string())
        .unwrap_or_default();
    let removable = status.would_remove.len();
    let about = format!(
        "{} of {} used",
        shown(status.used_bytes),
        shown(status.max_total_bytes)
    );
    listing::dialog(
        id,
        false,
        html! {
            form method="post" action="/settings/artifacts/project" data-busy="Saving\u{2026}" {
                input type="hidden" name="request_id" value=(fresh_request_id());
                input type="hidden" name="project" value=(key);
                (listing::dialog_parts(id, &format!("Space for {}", row.name), &about, html! {
                    section {
                        div.set-pair {
                            (size_field(&format!("total-{key}"), "max_total_mib", "Largest total",
                                &total, server_max))
                            div.field {
                                label.label for={ "revisions-" (key) } { "Revisions kept" }
                                input.input id={ "revisions-" (key) } type="text" name="max_revisions"
                                    value=(revisions) inputmode="numeric" autocomplete="off"
                                    placeholder="No limit" aria-describedby={ "revisions-" (key) "-hint" };
                                p.hint id={ "revisions-" (key) "-hint" } { "Empty keeps every one" }
                            }
                        }
                        @if removable == 0 {
                            p.hint { "Nothing would be removed now." }
                        } @else {
                            div.field {
                                h3 { (files(removable)) " can go, " (shown(status.would_free_bytes)) }
                                ul.set-files {
                                    @for d in status.would_remove.iter().take(LISTED) {
                                        li.hint {
                                            a href={ "/p/" (key) "/" (d.issue.rsplit('-').next().unwrap_or_default())
                                                "/artifacts?artifact=" (d.artifact_id) "&revision=" (d.revision) } {
                                                (d.issue) " " (d.artifact) ", revision " (d.revision)
                                            }
                                            " (" (shown(d.size)) ")"
                                        }
                                    }
                                    @if removable > LISTED {
                                        li.hint { "and " (removable - LISTED) " more" }
                                    }
                                }
                            }
                        }
                    }
                    footer {
                        @if removable > 0 {
                            button.btn.val-remove data-variant="ghost" type="button" data-action="open-dialog"
                                data-dialog={ "free-" (key) } {
                                (shell::icon(listing::ICON_TRASH)) "Free space now"
                            }
                        }
                        (listing::cancel())
                        button.btn type="submit" { "Save" }
                    }
                }))
            }
        },
    )
}

fn free_dialog(row: &ProjectRow) -> Markup {
    let id = format!("free-{}", row.key);
    let n = files(row.status.would_remove.len());
    let warning = format!(
        "This frees {} in {}. It cannot be undone.",
        shown(row.status.would_free_bytes),
        row.name
    );
    listing::dialog(
        &id,
        false,
        html! {
            form method="post" action="/settings/artifacts/free" data-busy="Removing\u{2026}" {
                input type="hidden" name="request_id" value=(fresh_request_id());
                input type="hidden" name="project" value=(row.key);
                (listing::dialog_parts(&id, &format!("Remove {n}?"), &warning, html! {
                    footer {
                        (listing::cancel())
                        button.btn type="submit" data-variant="destructive" { "Remove " (n) }
                    }
                }))
            }
        },
    )
}

pub(super) fn view(data: &PageData) -> Markup {
    let Some(tab) = &data.artifacts else {
        return html! {};
    };
    html! {
        (flash(tab.notice, tab.error.as_deref()))
        (limits_form(&tab.storage))
        (threads_form(tab.thread_keep_days))
        (card("artifact-space-heading", "Space by project", None,
            "How much is used and what may be removed", html! {}, html! {
            section {
                @if tab.projects.is_empty() {
                    (quiet(super::view::ICON_ARCHIVE, html! {
                        strong { "Nothing stored yet" }
                        "Projects show up here with the space their artifacts use."
                    }, html! {}))
                } @else {
                    ul.val-rows.set-space-rows {
                        @for row in &tab.projects { (project_row(row, tab.storage.max_project_bytes)) }
                    }
                }
            }
        }))
    }
}
