//! Reading the attention inbox over the API and MCP: the items the `/inbox`
//! page lists, with its filters, for the projects the caller may use. Only
//! reads; the actions that settle an item stay on the page, with people.

use aurora_store::auth::Principal;
use aurora_store::inbox::Kind;
use aurora_store::inbox_triage::{self, Triaged};
use aurora_store::{Rejection, Store, StoreError, now_millis};
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};

use crate::auth::Access;
use crate::routes::{ApiError, ApiQuery, ApiResult};

/// The page's filters. An empty text is no filter.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Filter {
    pub(crate) project: Option<String>,
    pub(crate) kind: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct Inbox {
    /// Items waiting now in every project the caller may use, before the
    /// filters: the navigation's number for that caller.
    pub(crate) count: usize,
    /// The items the filters keep that wait now, in the inbox's order.
    pub(crate) items: Vec<Triaged>,
    /// The items the filters keep that are put aside, in the inbox's order.
    pub(crate) deferred: Vec<Triaged>,
}

fn given(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// The inbox as `access` may see it, with the personal items of `viewer`.
/// `403` for a project the caller may not use, `422` for an unknown kind.
pub(crate) async fn read(
    store: &Store,
    access: &Access,
    viewer: i64,
    filter: Filter,
) -> ApiResult<Inbox> {
    let project = given(filter.project);
    let kind = match given(filter.kind) {
        Some(text) => Some(Kind::parse(&text).ok_or_else(|| {
            ApiError::from(StoreError::from(Rejection::Invalid(format!(
                "kind must be one of {}",
                Kind::ALL.map(Kind::as_str).join(", ")
            ))))
        })?),
        None => None,
    };
    if let Some(key) = &project {
        access.check_project(key)?;
    }
    let allowed = access.allowed().map(<[String]>::to_vec);
    let inbox = store
        .read(move |c| -> Result<Inbox, StoreError> {
            let all = inbox_triage::triaged(c, now_millis(), allowed.as_deref(), Some(viewer))?;
            let count = all.iter().filter(|t| t.deferred_until.is_none()).count();
            let (deferred, items): (Vec<Triaged>, Vec<Triaged>) = all
                .into_iter()
                .filter(|t| {
                    let item = &t.ranked.item;
                    project.as_ref().is_none_or(|p| *p == item.project)
                        && kind.is_none_or(|k| item.has_signal(k))
                })
                .partition(|t| t.deferred_until.is_some());
            Ok(Inbox {
                count,
                items,
                deferred,
            })
        })
        .await?;
    Ok(inbox)
}

/// `GET /api/v1/inbox`.
pub(crate) async fn get_inbox(
    State(store): State<Store>,
    Extension(access): Extension<Access>,
    Extension(principal): Extension<Principal>,
    ApiQuery(filter): ApiQuery<Filter>,
) -> ApiResult<Response> {
    let inbox = read(&store, &access, principal.user_id, filter).await?;
    Ok(Json(inbox).into_response())
}
