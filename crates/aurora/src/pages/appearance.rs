//! The "Appearance" page: a person's own theme, accent colour and sidebar. A
//! plain form, so it works without the script; it carries a request id, and the
//! change goes through the store with its event. With the script, `assets/app.js`
//! previews a theme or accent as it is chosen; only the form keeps it.

use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::preferences::{self, Accent, Appearance, AppearanceChange, Theme};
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

fn theme_words(choice: Theme) -> (&'static str, &'static str) {
    match choice {
        Theme::Auto => (
            "Automatic",
            "Light or dark, following your system's setting.",
        ),
        Theme::Light => ("Light", "Always light, in warm ivory."),
        Theme::Dark => ("Dark", "Always dark, close to black."),
        Theme::Aurora => (
            "Aurora",
            "Dark, with a green, cyan and violet accent line that moves slowly. \
             It stops moving when your system asks to reduce motion.",
        ),
        Theme::Graphite => ("Graphite", "Always dark, in a softer grey."),
    }
}

fn accent_name(choice: Accent) -> &'static str {
    match choice {
        Accent::Iris => "Iris",
        Accent::Ember => "Ember",
        Accent::Lime => "Lime",
        Accent::Sky => "Sky",
        Accent::Rose => "Rose",
        Accent::Pearl => "Pearl",
    }
}

/// The groups of the form: field name, and the id of its first control.
const THEME_FIELD: (&str, &str, &str) = ("theme", "theme-auto", "Theme");
const ACCENT_FIELD: (&str, &str, &str) = ("accent", "accent-iris", "Accent colour");
const GLASS_FIELD: (&str, &str, &str) = ("glass", "glass-on", "Glass sidebar");

type Field = (&'static str, &'static str, &'static str);

/// What the page has to say above the form.
enum Outcome<'a> {
    Shown,
    Saved,
    /// One field's value is not a choice: said at that field.
    BadChoice(Field, &'a str),
    /// Anything else that stopped the save: said for the whole form.
    Refused(&'a str),
}

fn view(user: &User, chosen: Appearance, outcome: Outcome<'_>) -> Markup {
    let mut frame = Frame::new("Appearance", "appearance");
    frame.user = Some(user);
    let (saved, bad, error) = match outcome {
        Outcome::Shown => (false, None, None),
        Outcome::Saved => (true, None, None),
        Outcome::BadChoice(field, message) => (false, Some((field, message)), None),
        Outcome::Refused(message) => (false, None, Some(message)),
    };
    let message_for = |field: Field| {
        bad.filter(|(named, _)| *named == field)
            .map(|(_, message)| message)
    };
    let described = |field: Field| message_for(field).map(|_| format!("{}-error", field.0));
    layout(
        &frame,
        html! {
            section.page {
                h1 { "Appearance" }
                p { "These settings are yours alone." }
                (flash(saved.then_some("Your appearance was saved."), error))
                @if let Some(((_, id, label), message)) = bad {
                    (error_summary(&[FieldError { id, label, message }]))
                }
                form method="post" action="/appearance" data-busy="Saving\u{2026}" data-appearance {
                    input type="hidden" name="request_id" value=(fresh_request_id());
                    fieldset.theme-choices aria-describedby=[described(THEME_FIELD)] {
                        legend { (label_text(THEME_FIELD.2, true)) }
                        @for choice in Theme::ALL {
                            @let value = choice.as_str();
                            @let (name, description) = theme_words(choice);
                            div.theme-choice {
                                label.check for={ "theme-" (value) } {
                                    input type="radio" id={ "theme-" (value) } name="theme"
                                        value=(value) required checked[choice == chosen.theme]
                                        data-scheme=(theme::color_scheme(choice))
                                        aria-describedby={ "theme-" (value) "-hint" };
                                    (name)
                                }
                                p.hint id={ "theme-" (value) "-hint" } { (description) }
                            }
                        }
                        (field_error(THEME_FIELD.0, message_for(THEME_FIELD)))
                    }
                    fieldset.theme-choices aria-describedby=[described(ACCENT_FIELD)] {
                        legend { (label_text(ACCENT_FIELD.2, true)) }
                        div.accent-choices {
                            @for choice in Accent::ALL {
                                @let value = choice.as_str();
                                label.check for={ "accent-" (value) } {
                                    input type="radio" id={ "accent-" (value) } name="accent"
                                        value=(value) required checked[choice == chosen.accent];
                                    span.accent-dot data-swatch=(value) aria-hidden="true" {}
                                    (accent_name(choice))
                                }
                            }
                        }
                        (field_error(ACCENT_FIELD.0, message_for(ACCENT_FIELD)))
                    }
                    fieldset.theme-choices aria-describedby=[described(GLASS_FIELD)] {
                        legend { (label_text(GLASS_FIELD.2, true)) }
                        p.hint { "Lets the colour behind the sidebar show through it." }
                        div.accent-choices {
                            @for (value, name) in [("on", "On"), ("off", "Off")] {
                                label.check for={ "glass-" (value) } {
                                    input type="radio" id={ "glass-" (value) } name="glass"
                                        value=(value) required
                                        checked[value == theme::glass_word(chosen.glass)];
                                    (name)
                                }
                            }
                        }
                        (field_error(GLASS_FIELD.0, message_for(GLASS_FIELD)))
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
    /// A form without it, or without `glass`, keeps what is stored.
    accent: Option<String>,
    glass: Option<String>,
    request_id: Option<String>,
}

pub(super) async fn save(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<SaveForm>,
) -> Result<Response, ApiError> {
    let user_id = principal.user_id;
    let wanted_theme = form.theme.unwrap_or_default();
    let (accent, glass) = (form.accent, form.glass);
    let bad_field = if Theme::parse(&wanted_theme).is_none() {
        Some(THEME_FIELD)
    } else if accent
        .as_deref()
        .is_some_and(|a| Accent::parse(a).is_none())
    {
        Some(ACCENT_FIELD)
    } else if glass
        .as_deref()
        .is_some_and(|g| theme::parse_glass(g).is_none())
    {
        Some(GLASS_FIELD)
    } else {
        None
    };
    // An empty part stands for a field the form did not send; no choice is empty.
    let digest = [
        b"appearance".as_slice(),
        wanted_theme.as_bytes(),
        accent.as_deref().unwrap_or_default().as_bytes(),
        glass.as_deref().unwrap_or_default().as_bytes(),
    ];
    let (theme_value, accent_value, glass_value) =
        (wanted_theme.clone(), accent.clone(), glass.clone());
    let result = apply(
        &store,
        &principal,
        form.request_id.as_deref(),
        &digest,
        move |tx| {
            let glass = match glass_value.as_deref() {
                None => None,
                Some(word) => Some(theme::parse_glass(word).ok_or_else(|| {
                    aurora_store::StoreError::Rejected(aurora_store::Rejection::Invalid(
                        "glass sidebar must be on or off".into(),
                    ))
                })?),
            };
            let change = AppearanceChange {
                theme: Some(&theme_value),
                accent: accent_value.as_deref(),
                glass,
            };
            preferences::set_appearance(tx, now_millis(), user_id, change).map(|_| ())
        },
    )
    .await;
    if let Err(err) = result {
        let user = store
            .read(move |c| store_auth::get_user(c, user_id))
            .await?;
        let outcome = match bad_field {
            Some(field) => Outcome::BadChoice(field, err.message()),
            None => Outcome::Refused(err.message()),
        };
        return Ok(html_response(
            err.status(),
            view(&user, theme::current(), outcome),
        ));
    }
    // A repeated form changes nothing, so the cookies follow what is stored
    // and not what the form said.
    let stored = store
        .read(move |c| preferences::appearance(c, user_id))
        .await?;
    let mut response = Redirect::to("/appearance?done=saved").into_response();
    for cookie in theme::cookies(stored) {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
    Ok(response)
}
