//! The Windows worker program the server ships with, offered to the owner on
//! the Workers page. It is one fixed file: the address carries no name or
//! path, so nothing else can be asked for.

use std::path::PathBuf;

use aurora_store::auth::Principal;
use axum::Extension;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};

use super::{html_response, view};

pub const FILE_NAME: &str = "aurora-worker.exe";
pub(super) const DOWNLOAD_PATH: &str = "/settings/workers/aurora-worker.exe";

/// Where the program is looked for.
#[derive(Debug, Clone)]
pub struct WorkerProgram(Option<PathBuf>);

impl WorkerProgram {
    /// `configured` (`--worker-program`), else the file beside this server.
    pub fn locate(configured: Option<PathBuf>) -> WorkerProgram {
        WorkerProgram(configured.or_else(|| {
            let server = std::env::current_exe().ok()?;
            Some(server.parent()?.join(FILE_NAME))
        }))
    }

    pub(super) fn present(&self) -> bool {
        self.0.as_ref().is_some_and(|path| path.is_file())
    }
}

/// `GET /settings/workers/aurora-worker.exe`, owner only.
pub(super) async fn download(
    Extension(principal): Extension<Principal>,
    Extension(program): Extension<WorkerProgram>,
) -> Response {
    let refuse =
        |status, title, text| html_response(status, view::message(title, text, None, None));
    if !principal.is_owner() {
        return refuse(
            StatusCode::FORBIDDEN,
            "Not allowed",
            "Only the owner can download the worker.",
        );
    }
    let bytes = match &program.0 {
        Some(path) => tokio::fs::read(path).await.ok(),
        None => None,
    };
    let Some(bytes) = bytes else {
        return refuse(
            StatusCode::NOT_FOUND,
            "No worker program",
            "This server has no aurora-worker.exe to offer. The Workers page says how to add it.",
        );
    };
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"aurora-worker.exe\"",
            ),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        bytes,
    )
        .into_response()
}
