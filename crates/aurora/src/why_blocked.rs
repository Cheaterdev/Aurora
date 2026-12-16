//! REST handlers for "why is this blocked": every block the execution gates
//! hold on a card or a run now. The rules live in `aurora_store::why_blocked`.

use aurora_store::Store;
use aurora_store::why_blocked;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};

use crate::auth::Access;
use crate::routes::ApiResult;

/// The active blocks on a card.
pub(crate) async fn for_issue(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let list = store
        .read(move |c| why_blocked::for_issue(c, &key, number))
        .await?;
    Ok(Json(list).into_response())
}

/// The active blocks on a run. A restricted key sees only its projects' runs.
pub(crate) async fn for_run(
    State(store): State<Store>,
    Extension(access): Extension<Access>,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    let list = store.read(move |c| why_blocked::for_run(c, id)).await?;
    access.check_project(&list.project)?;
    Ok(Json(list).into_response())
}
