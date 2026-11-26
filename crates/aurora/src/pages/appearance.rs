//! The "Appearance" page: a person's own theme. A plain form, so it works
//! without the script; it carries a request id, and the change goes through the
//! store with its event.

use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::preferences::{self, Theme};
use aurora_store::{Store, now_millis};
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use maud::{Markup, html};
use serde::Deserialize;

use super::contexts::{apply, fresh_request_id};
use super::forms::{FieldError, error_summary, field_error, flash, label_text};
use super::view::{Frame, layout};
use super::{html_response, no_store, theme};
use crate::routes::ApiError;

fn words(choice: Theme) -> (&'static str, &'static str) {
    match choice {
        Theme::Auto => (
            "Automatic",
            "Light or dark, following your system's setting.",
        ),
        Theme::Light => ("Light", "Always light."),
        Theme::Dark => ("Dark", "Always dark."),
        Theme::Aurora => (
            "Aurora",
            "Dark, with a green, cyan and violet accent line that moves slowly. \
             It stops moving when your system asks to reduce motion.",
        ),
    }
}

/// What the page has to say above the form.
enum Outcome<'a> {
    Shown,
    Saved,
    /// The choice is not a theme: said at the field.
    BadChoice(&'a str),
    /// Anything else that stopped the save: said for the whole form.
    Refused(&'a str),
}

fn view(user: &User, chosen: Theme, outcome: Outcome<'_>) -> Markup {
    let mut frame = Frame::new("Appearance", "appearance");
    frame.user = Some(user);
    let (saved, refused, error) = match outcome {
        Outcome::Shown => (false, None, None),
        Outcome::Saved => (true, None, None),
        Outcome::BadChoice(message) => (false, Some(message), None),
        Outcome::Refused(message) => (false, None, Some(message)),
    };
    layout(
        &frame,
        html! {
            section.page {
                h1 { "Appearance" }
                p { "These settings are yours alone." }
                (flash(saved.then_some("Your theme was saved."), error))
                @if let Some(message) = refused {
                    (error_summary(&[FieldError { id: "theme-auto", label: "Theme", message }]))
                }
                form method="post" action="/appearance" data-busy="Saving\u{2026}" {
                    input type="hidden" name="request_id" value=(fresh_request_id());
                    fieldset.theme-choices
                        aria-describedby=[refused.map(|_| "theme-error")] {
                        legend { (label_text("Theme", true)) }
                        @for choice in Theme::ALL {
                            @let value = choice.as_str();
                            @let (name, description) = words(choice);
                            div.theme-choice {
                                label.check for={ "theme-" (value) } {
                                    input type="radio" id={ "theme-" (value) } name="theme"
                                        value=(value) required checked[choice == chosen]
                                        aria-describedby={ "theme-" (value) "-hint" };
                                    (name)
                                }
                                p.hint id={ "theme-" (value) "-hint" } { (description) }
                            }
                        }
                        (field_error("theme", refused))
                    }
                    button.primary type="submit" { "Save" }
                }
            }
        },
    )
}

#[derive(Deserialize)]
pub(super) struct DoneQuery {
    done: Option<String>,
}

pub(super) async fn page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<DoneQuery>,
) -> Result<Response, ApiError> {
    let user = store
        .read(move |c| store_auth::get_user(c, principal.user_id))
        .await?;
    let outcome = match query.done.as_deref() {
        Some("saved") => Outcome::Saved,
        _ => Outcome::Shown,
    };
    Ok(no_store(html_response(
        StatusCode::OK,
        view(&user, theme::current(), outcome),
    )))
}

#[derive(Deserialize)]
pub(super) struct SaveForm {
    theme: Option<String>,
    request_id: Option<String>,
}

pub(super) async fn save(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<SaveForm>,
) -> Result<Response, ApiError> {
    let user_id = principal.user_id;
    let choice = form.theme.unwrap_or_default();
    let wanted = choice.clone();
    let result = apply(
        &store,
        &principal,
        form.request_id.as_deref(),
        &[b"appearance", choice.as_bytes()],
        move |tx| preferences::set_theme(tx, now_millis(), user_id, &wanted).map(|_| ()),
    )
    .await;
    if let Err(err) = result {
        let user = store
            .read(move |c| store_auth::get_user(c, user_id))
            .await?;
        let outcome = match Theme::parse(&choice) {
            None => Outcome::BadChoice(err.message()),
            Some(_) => Outcome::Refused(err.message()),
        };
        return Ok(html_response(
            err.status(),
            view(&user, theme::current(), outcome),
        ));
    }
    // A repeated form changes nothing, so the cookie follows what is stored
    // and not what the form said.
    let stored = store.read(move |c| preferences::theme(c, user_id)).await?;
    let mut response = Redirect::to("/appearance?done=saved").into_response();
    if let Some(cookie) = theme::cookie(stored) {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
    Ok(response)
}
