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

use super::listing;
use super::shell;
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

fn area_row(entry: &NamedArea, owner: bool) -> Markup {
    let words = format!("{} {}", entry.name, entry.prefixes.join(" ")).to_lowercase();
    let menu_id = format!("area-menu-{}", entry.name.trim_start_matches('@'));
    html! {
        tr data-filter=(words) data-area-name=(entry.name) data-area-paths=(entry.prefixes.join("\n")) {
            th scope="row" { code.area-name { (entry.name) } }
            td {
                div.paths {
                    @for prefix in &entry.prefixes {
                        span.badge data-variant="secondary" { code { (prefix) } }
                    }
                }
            }
            @if owner {
                td.row-tools {
                    (listing::menu(&menu_id, &entry.name, html! {
                        button role="menuitem" type="button" data-action="open-dialog" data-dialog="area-name"
                            data-fill-original=(entry.name) data-fill-name=(entry.name.trim_start_matches('@'))
                            data-fill-paths=(entry.prefixes.join("\n")) {
                            (shell::icon(listing::ICON_EDIT)) "Edit"
                        }
                        button.danger-item role="menuitem" type="button" data-action="remove-area"
                            data-name=(entry.name) {
                            (shell::icon(listing::ICON_TRASH)) "Remove"
                        }
                    }))
                }
            }
        }
    }
}

fn area_dialog() -> Markup {
    listing::dialog(
        "area-name",
        false,
        html! {
            form data-form="area-name" {
                (listing::dialog_parts("area-name", "Named area",
                    "Tasks that touch the same paths are kept apart.", html! {
                    section {
                        input type="hidden" name="original";
                        div.field {
                            label for="area-name-name" { "Name" }
                            div.input-group {
                                span data-align="inline-start" { "@" }
                                input #area-name-name name="name" required maxlength="40"
                                    placeholder="store" spellcheck="false"
                                    autocomplete="off";
                            }
                        }
                        div.field {
                            label for="area-name-paths" { "Folders and files" }
                            textarea.textarea.mono #area-name-paths name="paths" rows="4" required
                                spellcheck="false" placeholder="crates/aurora-store\ndocs/api.md"
                                aria-describedby="area-name-paths-hint" {}
                            p.hint #area-name-paths-hint {
                                "One per line, from the repository's top folder. At most " (MAX_PREFIXES) "."
                            }
                        }
                        p.field-msg role="alert" {}
                    }
                    footer {
                        (listing::cancel())
                        button.btn data-variant="primary" type="submit" { "Save name" }
                    }
                }))
            }
        },
    )
}

fn text_sheet(map: &[NamedArea]) -> Markup {
    listing::sheet(
        "areas-text",
        "Edit named areas as text",
        "One name per line: the name, an equals sign, then its paths separated by commas. Saving replaces the whole list.",
        false,
        html! {
            section {
                label.sr-only for="f-area-map" { "Names and paths" }
                textarea.textarea.mono.json-box #f-area-map rows="14" spellcheck="false"
                    placeholder="@store = crates/aurora-store" {
                    "\n" (as_lines(map))
                }
                p.hint { "At most " (MAX_NAMES) " names and " (MAX_PREFIXES) " paths each." }
                p.field-msg #area-map-msg role="alert" {}
            }
            footer {
                (listing::cancel())
                button.btn data-variant="primary" type="button" data-action="save-area-map" { "Save names" }
            }
        },
    )
}

pub(super) fn view(data: &AreaMapPage) -> Markup {
    let key = &data.project.key;
    let title = format!("Named areas of {key}");
    let mut frame = Frame::new(&title, "areas");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    let owner = data.user.role == Role::Owner;
    let paths: usize = data.map.iter().map(|entry| entry.prefixes.len()).sum();
    let summary = Some(html! {
        @if data.map.is_empty() {
            "No named areas yet."
        } @else {
            (listing::count(data.map.len(), "name", "names")) " · " (listing::count(paths, "path", "paths"))
        }
    });
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page.area-map-page #list-page {
                (listing::head("Named areas", summary, html! {
                    @if !data.map.is_empty() {
                        (listing::filter("Filter names or paths", "Filter names or paths"))
                    }
                    @if owner {
                        button.btn data-variant="outline" type="button" data-action="open-dialog"
                            data-dialog="areas-text" aria-controls="areas-text" {
                            (shell::icon(listing::ICON_EDIT)) "Edit as text"
                        }
                    }
                }))
                (listing::about(
                    "A name such as @store stands for folders or files of the repository",
                    html! {
                        "A task that touches @store is compared with other tasks by those paths. "
                        "A name that is not listed here counts as touching everything."
                    },
                ))
                section #area-map aria-label="Names" {
                    @if data.map.is_empty() {
                        // An owner gets the dashed "New name" row instead.
                        @if !owner {
                            div.empty {
                                header {
                                    figure { (shell::icon(listing::ICON_AT)) }
                                    h2 { "No named areas yet" }
                                    p { "Only an owner can name areas." }
                                }
                            }
                        }
                    } @else {
                        div.table-container {
                            table.table {
                                thead {
                                    tr {
                                        th scope="col" { "Name" }
                                        th scope="col" { "Folders and files" }
                                        @if owner { th scope="col" { span.sr-only { "Actions" } } }
                                    }
                                }
                                tbody {
                                    @for entry in &data.map { (area_row(entry, owner)) }
                                }
                            }
                        }
                    }
                    @if owner && data.map.len() < MAX_NAMES {
                        div.item-group {
                            (listing::new_row("area-name", "New name",
                                &format!("At most {MAX_NAMES} names, {MAX_PREFIXES} paths each.")))
                        }
                    }
                }
                (listing::none_found("name", "Filter by a name or a path."))
                @if owner {
                    (area_dialog())
                    (text_sheet(&data.map))
                } @else if !data.map.is_empty() {
                    p.hint { "Only an owner can change the names." }
                }
            }
        },
    )
}
