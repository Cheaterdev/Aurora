//! The Artifacts tab of the Settings page: the size limits, each project's
//! retention, the dry run and "free space now". The rules live in
//! `aurora_store::artifacts` and `aurora_store::artifact_retention`.

use aurora_store::artifact_retention::{self, RetentionChange, RetentionStatus};
use aurora_store::artifacts::{
    self, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_PROJECT_BYTES, SettingsChange, StorageSettings,
};
use aurora_store::auth::Principal;
use aurora_store::{Store, StoreError, now_millis, projects};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect};
use axum::{Extension, Form};
use maud::{Markup, html};
use serde::Deserialize;

use super::contexts::{apply, fresh_request_id};
use super::forms::flash;
use super::settings::PageData;
use super::{PageResult, html_response};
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
    pub notice: Option<&'static str>,
    pub error: Option<String>,
}

pub(super) async fn load(store: &Store, done: Option<&str>) -> Result<ArtifactsTab, StoreError> {
    let notice = match done {
        Some("saved") => {
            Some("Saved. Nothing is removed until the next upload or \"Free space now\".")
        }
        Some("freed") => Some("The listed files were removed."),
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

fn shown_mib(bytes: i64) -> String {
    format!("{:.1} MiB", bytes as f64 / MIB)
}

fn size_field(id: &str, name: &str, label: &str, value: &str, placeholder: &str) -> Markup {
    html! {
        div.field {
            label.label for=(id) { (label) }
            input.input id=(id) type="text" name=(name) value=(value) inputmode="decimal"
                autocomplete="off" placeholder=(placeholder);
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
        section.settings-group aria-labelledby="artifact-limits-heading" {
            h3 #artifact-limits-heading { "Size limits" }
            p.hint {
                "Defaults: " (mib(DEFAULT_MAX_FILE_BYTES)) " MiB per file and "
                (mib(DEFAULT_MAX_PROJECT_BYTES)) " MiB (1 GiB) per project. An empty field uses "
                "the default. Files are kept in " code { (storage.dir) } "."
            }
            form.settings-form method="post" action="/settings/artifacts/limits" data-busy="Saving\u{2026}" {
                input type="hidden" name="request_id" value=(fresh_request_id());
                (size_field("artifact-max-file", "max_file_mib", "Largest file (MiB)",
                    &own(storage.max_file_bytes, DEFAULT_MAX_FILE_BYTES), &mib(DEFAULT_MAX_FILE_BYTES)))
                (size_field("artifact-max-project", "max_project_mib", "Largest total per project (MiB)",
                    &own(storage.max_project_bytes, DEFAULT_MAX_PROJECT_BYTES), &mib(DEFAULT_MAX_PROJECT_BYTES)))
                div.row.settings-actions {
                    button.btn type="submit" { "Save limits" }
                }
            }
        }
    }
}

fn project_part(row: &ProjectRow, server_max: i64) -> Markup {
    let status = &row.status;
    let key = row.key.as_str();
    let total = status.settings.max_total_bytes.map(mib).unwrap_or_default();
    let revisions = status
        .settings
        .max_revisions
        .map(|n| n.to_string())
        .unwrap_or_default();
    let heading = format!("retention-{key}");
    html! {
        section.settings-group aria-labelledby=(heading) {
            h3 id=(heading) { "Retention for " (row.name) " (" (key) ")" }
            p {
                (shown_mib(status.used_bytes)) " used of " (shown_mib(status.max_total_bytes)) "."
            }
            form.settings-form method="post" action="/settings/artifacts/project" data-busy="Saving\u{2026}" {
                input type="hidden" name="request_id" value=(fresh_request_id());
                input type="hidden" name="project" value=(key);
                (size_field(&format!("total-{key}"), "max_total_mib", "Largest total (MiB)",
                    &total, &mib(server_max)))
                div.field {
                    label.label for={ "revisions-" (key) } { "Revisions kept per artifact" }
                    input.input id={ "revisions-" (key) } type="text" name="max_revisions"
                        value=(revisions) inputmode="numeric" autocomplete="off"
                        placeholder="No limit";
                }
                div.row.settings-actions {
                    button.btn type="submit" { "Save retention" }
                }
            }
            @if status.would_remove.is_empty() {
                p.hint { "Retention would remove nothing now." }
            } @else {
                p {
                    "Would remove " (status.would_remove.len()) " file(s), "
                    (shown_mib(status.would_free_bytes)) ":"
                }
                ul {
                    @for d in status.would_remove.iter().take(LISTED) {
                        li {
                            a href={ "/p/" (key) "/" (d.issue.rsplit('-').next().unwrap_or_default())
                                "/artifacts?artifact=" (d.artifact_id) "&revision=" (d.revision) } {
                                (d.issue) " " (d.artifact) ", revision " (d.revision)
                            }
                            " (" (shown_mib(d.size)) ")"
                        }
                    }
                }
                @if status.would_remove.len() > LISTED {
                    p.hint { "And " (status.would_remove.len() - LISTED) " more." }
                }
                form method="post" action="/settings/artifacts/free" data-busy="Removing\u{2026}" {
                    input type="hidden" name="request_id" value=(fresh_request_id());
                    input type="hidden" name="project" value=(key);
                    button.btn type="submit" data-variant="destructive" { "Free space now" }
                }
            }
        }
    }
}

pub(super) fn view(data: &PageData) -> Markup {
    let Some(tab) = &data.artifacts else {
        return html! {};
    };
    html! {
        (flash(tab.notice, None))
        @if let Some(error) = &tab.error {
            p.field-msg role="alert" { (error) }
        }
        (limits_form(&tab.storage))
        section.settings-group {
            p.hint {
                "Over a limit, the oldest files go first, those of completed tasks before others. "
                "Approved revisions and the newest revision of every artifact are always kept, "
                "and a removed revision keeps its hash, size and origin."
            }
        }
        @for row in &tab.projects {
            (project_part(row, tab.storage.max_project_bytes))
        }
    }
}
