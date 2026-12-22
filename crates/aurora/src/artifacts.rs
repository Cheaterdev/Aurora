//! REST handlers for the artifacts of a card. The rules, the limits and the
//! serving policy live in `aurora_store::artifacts`; this module reads the
//! upload, stores the file and answers downloads with the headers that keep an
//! uploaded file from running script in this origin.
//!
//! An upload is the raw request body (`POST` with `?name=`; the media type is
//! the `Content-Type` header or `?media_type=`). The id-of-request layer does
//! not buffer it ([`crate::idem::is_upload`]); the handler reads it up to the
//! size limit, stores the file, then writes the row and its events in one
//! transaction on the writer.

use std::path::PathBuf;

use aurora_store::artifact_retention::{self, RetentionChange};
use aurora_store::artifact_review;
use aurora_store::artifacts::{
    self, Content, NewArtifact, NewRevision, SettingsChange, StorageSettings,
};
use aurora_store::auth::Principal;
use aurora_store::failpoints::{self, Point};
use aurora_store::{Store, StoreError, fsio, now_millis};
use axum::body::{Body, to_bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::idem;
use crate::routes::{ApiError, ApiJson, ApiQuery, ApiResult};

/// The policy sent with every file. `sandbox` without `allow-scripts` and
/// `default-src 'none'` stop a script in the file, should a browser ever
/// treat it as a page; `nosniff` stops the browser from deciding on its own
/// that a file is HTML.
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; sandbox";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UploadQuery {
    /// The artifact's name; required for a new artifact, unused for a revision.
    name: Option<String>,
    kind: Option<String>,
    /// Instead of the `Content-Type` header.
    media_type: Option<String>,
    /// A run of this card that made the file.
    run: Option<i64>,
    /// The source revision (a commit) the file was made from.
    source_revision: Option<String>,
}

pub(crate) async fn list(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let found = store
        .read(move |c| artifacts::list_artifacts(c, &key, number))
        .await?;
    Ok(Json(found).into_response())
}

pub(crate) async fn get(
    State(store): State<Store>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let found = store
        .read(move |c| artifacts::get_artifact(c, &key, id))
        .await?;
    Ok(Json(found).into_response())
}

pub(crate) async fn upload(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiQuery(query): ApiQuery<UploadQuery>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    let Some(name) = query.name.clone() else {
        return Err(ApiError::from(StoreError::from(
            aurora_store::Rejection::Invalid("give the artifact's name as ?name=".into()),
        )));
    };
    let kind = query.kind.clone();
    let (revision, digest, stored) = receive(&store, &key, None, &headers, &query, body).await?;
    let response = idem::json_upload(&store, StatusCode::CREATED, &digest, move |tx| {
        stored.require()?;
        artifacts::add_artifact(
            tx,
            now_millis(),
            &actor,
            &key,
            number,
            NewArtifact {
                name,
                kind,
                revision,
            },
        )
    })
    .await;
    sweep(&store).await;
    response
}

/// Deletes what retention marked. A failure only leaves files for the next
/// pass, so it does not fail the request that asked.
pub(crate) async fn sweep(store: &Store) {
    if let Err(err) = store.sweep_artifact_files().await {
        tracing::warn!(error = %err, "could not delete removed artifact files");
    }
}

/// The file an upload stored, to be checked inside the write of its row.
struct Stored {
    folder: PathBuf,
    sha256: String,
}

impl Stored {
    fn require(&self) -> Result<(), StoreError> {
        artifact_retention::require_file(&self.folder, &self.sha256)
    }
}

pub(crate) async fn add_revision(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiQuery(query): ApiQuery<UploadQuery>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    let (revision, digest, stored) =
        receive(&store, &key, Some(id), &headers, &query, body).await?;
    let response = idem::json_upload(&store, StatusCode::CREATED, &digest, move |tx| {
        stored.require()?;
        artifacts::add_revision(tx, now_millis(), &actor, &key, id, revision)
    })
    .await;
    sweep(&store).await;
    response
}

/// Reads the body within the limits, stores the file and returns the revision
/// to write with the digest that fingerprints the request.
async fn receive(
    store: &Store,
    key: &str,
    replaces: Option<i64>,
    headers: &HeaderMap,
    query: &UploadQuery,
    body: Body,
) -> ApiResult<(NewRevision, Vec<u8>, Stored)> {
    let declared = query
        .media_type
        .clone()
        .or_else(|| {
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let media_type = artifacts::clean_media_type(&declared)?;

    let at = store.path().to_path_buf();
    let (limits, folder) = store
        .read(move |c| Ok((artifacts::limits(c)?, artifacts::folder(c, &at)?)))
        .await?;
    let max = usize::try_from(limits.max_file_bytes).unwrap_or(usize::MAX);
    let bytes = to_bytes(body, max.saturating_add(1)).await.map_err(|_| {
        too_large(format!(
            "the upload is larger than {} bytes or was cut off",
            limits.max_file_bytes
        ))
    })?;
    if bytes.is_empty() {
        return Err(ApiError::from(StoreError::from(
            aurora_store::Rejection::Invalid("the file is empty".into()),
        )));
    }
    let size = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
    let project = key.to_string();
    if let Some(reason) = store
        .read(move |c| artifact_retention::check_room(c, &project, size, replaces))
        .await?
    {
        return Err(too_large(reason));
    }

    let target = folder.clone();
    let stored = tokio::task::spawn_blocking(move || {
        let sha256 = artifacts::put_file(&folder, &bytes)?;
        Ok::<_, std::io::Error>(sha256)
    })
    .await
    .map_err(|_| internal("storing the file panicked"))?;
    let sha256 = stored.map_err(|err| {
        if fsio::is_disk_full(&err) {
            ApiError::new(
                StatusCode::INSUFFICIENT_STORAGE,
                "the disk is full; nothing was saved. Free some space and repeat the request",
            )
        } else {
            tracing::error!(error = %err, "could not store an artifact file");
            internal("could not store the file")
        }
    })?;
    failpoints::hit(Point::ArtifactBeforeRow);

    let mut digest = Sha256::new();
    digest.update(sha256.as_bytes());
    digest.update(media_type.as_bytes());
    let file = Stored {
        folder: target,
        sha256: sha256.clone(),
    };
    Ok((
        NewRevision {
            content: Content::File { sha256, size },
            media_type,
            run_id: query.run,
            source_revision: query.source_revision.clone(),
        },
        digest.finalize().to_vec(),
        file,
    ))
}

fn too_large(message: String) -> ApiError {
    ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, message)
}

fn internal(message: &str) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, message)
}

/// Sends the file of one revision. Never redirects and never states a type
/// that is not on the allow-list.
pub(crate) async fn content(
    State(store): State<Store>,
    Path((key, id, number)): Path<(String, i64, i64)>,
) -> ApiResult<Response> {
    let at = store.path().to_path_buf();
    let (name, revision, folder) = store
        .read(move |c| {
            let (name, revision) = artifacts::get_revision(c, &key, id, number)?;
            Ok((name, revision, artifacts::folder(c, &at)?))
        })
        .await?;
    if revision.file_removed.is_some() {
        return Err(ApiError::new(
            StatusCode::GONE,
            "the file was removed by retention; the revision keeps its hash, size and origin",
        ));
    }
    let Some(sha256) = revision.sha256 else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "this revision is an external reference, not a stored file; its reference is in the revision's metadata",
        ));
    };
    let path = artifacts::file_path(&folder, &sha256)?;
    let bytes = tokio::task::spawn_blocking(move || std::fs::read(path))
        .await
        .map_err(|_| internal("reading the file panicked"))?
        .map_err(|err| {
            tracing::error!(error = %err, sha256, "an artifact file could not be read");
            ApiError::new(
                StatusCode::GONE,
                "the file is missing from the artifact folder",
            )
        })?;
    Ok(file_response(&revision.media_type, &name, bytes))
}

/// The response for a stored file: see the module docs of
/// `aurora_store::artifacts` for what is inline and what is an attachment.
pub(crate) fn file_response(media_type: &str, name: &str, bytes: Vec<u8>) -> Response {
    let serving = artifacts::serving(media_type, name);
    let disposition = format!(
        "{}; filename=\"{}\"",
        if serving.inline {
            "inline"
        } else {
            "attachment"
        },
        serving.file_name
    );
    let mut response = (StatusCode::OK, bytes).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(serving.content_type),
    );
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );
    response
}

pub(crate) async fn get_settings(State(store): State<Store>) -> ApiResult<Response> {
    let db = store.path().to_path_buf();
    let found: StorageSettings = store
        .read(move |c| artifacts::storage_settings(c, &db))
        .await?;
    Ok(Json(found).into_response())
}

pub(crate) async fn put_settings(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    ApiJson(change): ApiJson<SettingsChange>,
) -> ApiResult<Response> {
    let db = store.path().to_path_buf();
    idem::json(&store, StatusCode::OK, move |tx| {
        artifacts::change_settings(tx, now_millis(), &actor, &db, &change)
    })
    .await
}

/// A project's limits, its use and what a pass would remove now.
pub(crate) async fn get_retention(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let found = store
        .read(move |c| artifact_retention::status(c, &key))
        .await?;
    Ok(Json(found).into_response())
}

pub(crate) async fn put_retention(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(change): ApiJson<RetentionChange>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        artifact_retention::change(tx, now_millis(), &actor, &key, &change)
    })
    .await
}

/// Removes now what the dry run lists.
pub(crate) async fn run_retention(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let response = idem::json(&store, StatusCode::OK, move |tx| {
        let removed = artifact_retention::free_now(tx, now_millis(), &actor, &key)?;
        Ok(json!({ "removed": removed }))
    })
    .await;
    sweep(&store).await;
    response
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DecisionBody {
    decision: artifact_review::Verdict,
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CommentBody {
    body: String,
}

/// The review of a revision: `{revision, state, decisions}`.
pub(crate) async fn get_review(
    State(store): State<Store>,
    Path((key, id, number)): Path<(String, i64, i64)>,
) -> ApiResult<Response> {
    let found = store
        .read(move |c| {
            let (_, revision) = artifacts::get_revision(c, &key, id, number)?;
            let decisions = artifact_review::decisions(c, revision.id)?;
            Ok(json!({
                "revision": revision.number,
                "state": revision.review_state,
                "decisions": decisions,
            }))
        })
        .await?;
    Ok(Json(found).into_response())
}

/// Approves or rejects the newest revision of an artifact. An agent's
/// decision is recorded but counts only when the project counts agent
/// approvals.
pub(crate) async fn decide(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id, number)): Path<(String, i64, i64)>,
    ApiJson(body): ApiJson<DecisionBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        artifact_review::decide(
            tx,
            now_millis(),
            &actor,
            &key,
            id,
            number,
            body.decision,
            body.reason.as_deref(),
        )
    })
    .await
}

pub(crate) async fn list_comments(
    State(store): State<Store>,
    Path((key, id, number)): Path<(String, i64, i64)>,
) -> ApiResult<Response> {
    let found = store
        .read(move |c| artifact_review::list_comments(c, &key, id, number))
        .await?;
    Ok(Json(found).into_response())
}

pub(crate) async fn add_comment(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id, number)): Path<(String, i64, i64)>,
    ApiJson(body): ApiJson<CommentBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        artifact_review::add_comment(tx, now_millis(), &actor, &key, id, number, &body.body)
    })
    .await
}
