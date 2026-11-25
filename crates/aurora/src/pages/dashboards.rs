//! The pages of declarative dashboards: the list (`/dashboards`) and one
//! dashboard (`/dashboards/{name}`). Both only read; definitions are saved
//! through the API (see `docs/dashboards.md`). The pages are for people, who
//! see every project; a key never reaches them.

use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::dashboards::{self, DashboardData, Summary};
use aurora_store::{Store, now_millis};
use axum::Extension;
use axum::extract::{Path, State};

use super::{PageResult, no_store, ok};

pub struct ListData {
    pub user: User,
    pub dashboards: Vec<Summary>,
}

pub struct ViewData {
    pub user: User,
    pub data: DashboardData,
}

pub(super) async fn list_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
) -> PageResult {
    let data = store
        .read(move |c| {
            Ok(ListData {
                user: store_auth::get_user(c, principal.user_id)?,
                dashboards: dashboards::list(c)?,
            })
        })
        .await?;
    Ok(no_store(ok(super::dashboards_view::list_page(&data))))
}

pub(super) async fn view_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(name): Path<String>,
) -> PageResult {
    let data = store
        .read(move |c| {
            Ok(ViewData {
                user: store_auth::get_user(c, principal.user_id)?,
                data: dashboards::data(c, &name, now_millis(), None)?,
            })
        })
        .await?;
    Ok(no_store(ok(super::dashboards_view::view_page(&data))))
}
