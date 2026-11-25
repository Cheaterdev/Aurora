//! The named areas page of a project (`/p/{key}/areas`): the map from a name
//! such as `@store` to the folders and files it stands for, and for an owner a
//! form that replaces it. The form is one line per name (`@store = crates/a,
//! docs/api.md`); `assets/app.js` turns it into the `PUT /projects/{key}/areas`
//! request, so the rules and the permission check are the API's.

use aurora_store::areas::{self, MAX_NAMES, MAX_PREFIXES, NamedArea};
use aurora_store::auth::{self as store_auth, Principal, Role, User};
use aurora_store::projects::{self, Project};
use aurora_store::{Store, StoreError};
use axum::Extension;
use axum::extract::{Path, State};
use maud::{Markup, html};

use super::view::{Frame, layout};
use super::{PageResult, no_store, ok};

pub struct AreaMapPage {
    pub user: User,
    pub project: Project,
    pub map: Vec<NamedArea>,
}

fn load(
    conn: &aurora_store::rusqlite::Connection,
    principal: &Principal,
    key: &str,
) -> Result<AreaMapPage, StoreError> {
    let project = projects::get_project(conn, key)?;
    Ok(AreaMapPage {
        user: store_auth::get_user(conn, principal.user_id)?,
        map: areas::get_map(conn, project.id)?,
        project,
    })
}

pub(super) async fn page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
) -> PageResult {
    let data = store.read(move |c| load(c, &principal, &key)).await?;
    Ok(no_store(ok(view(&data))))
}

/// The map as the form's text: one line per name.
fn as_lines(map: &[NamedArea]) -> String {
    map.iter()
        .map(|entry| format!("{} = {}", entry.name, entry.prefixes.join(", ")))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn view(data: &AreaMapPage) -> Markup {
    let key = &data.project.key;
    let title = format!("Named areas of {key}");
    let mut frame = Frame::new(&title, "areas");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    let owner = data.user.role == Role::Owner;
    layout(
        &frame,
        html! {
            article.page.area-map-page {
                nav.crumbs aria-label="Breadcrumb" {
                    a href={ "/p/" (key) } { (data.project.name) }
                    " / "
                    span { "Named areas" }
                }
                div.issue-head { h1 { "Named areas" } }
                p.hint {
                    "A name such as @store stands for folders or files of the repository. "
                    "A task that touches @store is compared with other tasks by those paths. "
                    "A name that is not listed here counts as touching everything."
                }
                section #area-map aria-labelledby="area-map-heading" {
                    h2 #area-map-heading { "Names" }
                    @if data.map.is_empty() {
                        p.empty { "No named areas yet" }
                    } @else {
                        ul.area-names {
                            @for entry in &data.map {
                                li {
                                    code { (entry.name) }
                                    " stands for "
                                    @for (index, prefix) in entry.prefixes.iter().enumerate() {
                                        @if index > 0 { ", " }
                                        code { (prefix) }
                                    }
                                }
                            }
                        }
                    }
                }
                @if owner {
                    section #area-map-edit aria-labelledby="area-map-edit-heading" {
                        h2 #area-map-edit-heading { "Edit" }
                        p.hint {
                            "One name per line: the name, an equals sign, then its folders or files separated by commas. "
                            "At most " (MAX_NAMES) " names and " (MAX_PREFIXES) " paths each. Saving replaces the whole list."
                        }
                        label for="f-area-map" { "Names and paths" }
                        textarea #f-area-map rows="8" spellcheck="false"
                            placeholder="@store = crates/aurora-store" {
                            "\n" (as_lines(&data.map))
                        }
                        div.row {
                            button type="button" data-action="save-area-map" { "Save names" }
                        }
                        p.field-msg #area-map-msg role="alert" {}
                    }
                } @else {
                    p.hint { "Only an owner can change the names." }
                }
            }
        },
    )
}
