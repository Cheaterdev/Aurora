//! The Appearance tab of Settings: a person's own theme and accent colour. A
//! plain form, so it works without the script; it carries a request id, and the
//! change goes through the store with its event. With the script, `assets/app.js`
//! previews a theme or accent as it is chosen; only the form keeps it. The form
//! posts to `/appearance`; a page request there redirects to the tab.

use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::preferences::{self, Accent, Appearance, AppearanceChange, Theme};
use aurora_store::{Store, now_millis};
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use maud::{Markup, html};
use serde::Deserialize;

use super::contexts::{apply, fresh_request_id};
use super::forms::{FieldError, error_summary, field_error, flash};
use super::settings_parts::card;
use super::{html_response, no_store, theme};
use crate::routes::ApiError;

fn theme_words(choice: Theme) -> (&'static str, &'static str) {
    match choice {
        Theme::Auto => ("Automatic", "follows your system"),
        Theme::Light => ("Light", "always light"),
        Theme::Dark => ("Dark", "always dark"),
        Theme::Aurora => ("Aurora", "dark with northern lights"),
        // No longer different from Dark; it is not offered, and a stored
        // choice of it is drawn as Dark.
        Theme::Graphite => ("Graphite", "always dark"),
    }
}

/// The themes the form offers.
fn offered() -> impl Iterator<Item = Theme> {
    Theme::ALL
        .into_iter()
        .filter(|choice| *choice != Theme::Graphite)
}

/// The choice a stored theme is shown as on the form.
fn shown_as(stored: Theme) -> Theme {
    if stored == Theme::Graphite {
        Theme::Dark
    } else {
        stored
    }
}

fn accent_name(choice: Accent) -> &'static str {
    match choice {
        Accent::Iris => "Iris",
        Accent::Ember => "Ember",
        Accent::Lime => "Lime",
        Accent::Sky => "Sky",
        Accent::Rose => "Rose",
        Accent::Pearl => "Neutral",
    }
}

/// The colours of a theme's picture: page, sidebar, card and text lines, the
/// component library's own light and dark values. They are that theme's own,
/// whatever theme the page is drawn in.
fn picture_colours(choice: Theme) -> [&'static str; 4] {
    match choice {
        Theme::Auto | Theme::Light => ["#ffffff", "#fafafa", "#f5f5f5", "#737373"],
        Theme::Dark | Theme::Aurora | Theme::Graphite => {
            ["#0a0a0a", "#171717", "#262626", "#a1a1a1"]
        }
    }
}

/// A small board: sidebar, two cards and an accent button.
fn scene([page, side, card, ink]: [&str; 4]) -> Markup {
    html! {
        rect width="160" height="96" fill=(page) {}
        rect width="36" height="96" fill=(side) {}
        @for y in [14, 26, 38] {
            rect x="8" y=(y) width="20" height="4" rx="2" fill=(ink) {}
        }
        @for x in [46, 102] {
            rect x=(x) y="24" width="48" height="56" rx="6" fill=(card) {}
            rect x=(x + 7) y="33" width="32" height="4" rx="2" fill=(ink) {}
            rect x=(x + 7) y="43" width="22" height="4" rx="2" fill=(ink) {}
        }
        rect.theme-picture-accent x="46" y="9" width="28" height="8" rx="4" {}
    }
}

fn picture(choice: Theme) -> Markup {
    html! {
        svg.theme-picture viewBox="0 0 160 96" aria-hidden="true" focusable="false" {
            (scene(picture_colours(choice)))
            // Automatic is light on one side of a slant and dark on the other.
            @if choice == Theme::Auto {
                svg viewBox="0 0 160 96" {
                    path d="M160 0V96H64L112 0Z" fill=(picture_colours(Theme::Dark)[0]) {}
                    rect x="116" y="24" width="34" height="56" rx="6"
                        fill=(picture_colours(Theme::Dark)[2]) {}
                    rect x="123" y="33" width="20" height="4" rx="2"
                        fill=(picture_colours(Theme::Dark)[3]) {}
                }
            }
            @if choice == Theme::Aurora {
                rect width="54" height="4" fill="#3ddc97" {}
                rect x="54" width="53" height="4" fill="#35c5e8" {}
                rect x="107" width="53" height="4" fill="#9b7bff" {}
            }
        }
    }
}

/// The groups of the form: field name, and the id of its first control.
const THEME_FIELD: (&str, &str, &str) = ("theme", "theme-auto", "Theme");
const ACCENT_FIELD: (&str, &str, &str) = ("accent", "accent-iris", "Accent colour");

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

/// Where the form lives now; `/appearance` only redirects here.
const TAB_ADDRESS: &str = "/settings/appearance";

fn preview() -> Markup {
    html! {
        section.appearance-preview aria-labelledby="appearance-preview-heading" {
            h3.sr-only #appearance-preview-heading { "Live preview" }
            div.appearance-preview-board {
                canvas.aurora-sky.aurora-sky-preview data-northern-lights aria-hidden="true" {}
                div.appearance-preview-bar {
                    (super::shell::sparkles(28))
                    strong { "Board" }
                    span.appearance-preview-action { "+ New card" }
                }
                div.appearance-preview-content {
                    ul {
                        li {
                            span.appearance-preview-dot.active aria-hidden="true" {}
                            div {
                                "Refresh onboarding copy"
                                small { "In progress" }
                            }
                        }
                        li {
                            span.appearance-preview-dot aria-hidden="true" {}
                            div {
                                "Review project labels"
                                small { "To do" }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Kept by the browser, not the server, so it is outside the form.
fn motion() -> Markup {
    card(
        "motion-heading",
        "Motion",
        None,
        "For the Aurora theme, in this browser",
        html! {
            input.input type="checkbox" role="switch" data-sparkle-motion-toggle
                aria-labelledby="motion-label";
        },
        html! {
            section {
                p.hint #motion-label {
                    "Animate northern lights and sparkles even when your system asks to reduce motion"
                }
            }
        },
    )
}

/// The Appearance tab of Settings, inside the Settings frame.
fn settings_view(user: &User, chosen: Appearance, outcome: Outcome<'_>) -> Markup {
    super::settings_view::tab(
        "settings",
        user,
        "appearance",
        html! {
            (form(chosen, outcome))
            (motion())
        },
    )
}

/// The form and what is said above it.
fn form(chosen: Appearance, outcome: Outcome<'_>) -> Markup {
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
    let choices = html! {
                section {
                    div.appearance-layout {
                        div.appearance-options {
                            fieldset.theme-choices aria-describedby=[described(THEME_FIELD)] {
                                legend { (THEME_FIELD.2) }
                                div.theme-cards {
                                    @for choice in offered() {
                                        @let value = choice.as_str();
                                        @let (name, description) = theme_words(choice);
                                        label.theme-card.surface-card for={ "theme-" (value) } {
                                            input.choice-input type="radio" id={ "theme-" (value) }
                                                name="theme" value=(value) required
                                                checked[choice == shown_as(chosen.theme)]
                                                data-scheme=(theme::color_scheme(choice))
                                                aria-labelledby={ "theme-" (value) "-name" }
                                                aria-describedby={ "theme-" (value) "-hint" };
                                            (picture(choice))
                                            span.theme-choice-copy {
                                                span.theme-name id={ "theme-" (value) "-name" } { (name) }
                                                span.hint id={ "theme-" (value) "-hint" } { (description) }
                                            }
                                        }
                                    }
                                }
                                (field_error(THEME_FIELD.0, message_for(THEME_FIELD)))
                            }
                            fieldset.theme-choices aria-describedby=[described(ACCENT_FIELD)] {
                                legend { (ACCENT_FIELD.2) }
                                div.accent-choices {
                                    @for choice in Accent::ALL {
                                        @let value = choice.as_str();
                                        label.accent-choice for={ "accent-" (value) }
                                            title=(accent_name(choice)) {
                                            input.choice-input type="radio" id={ "accent-" (value) }
                                                name="accent" value=(value) required
                                                checked[choice == chosen.accent];
                                            span.accent-dot data-swatch=(value) aria-hidden="true" {}
                                            span { (accent_name(choice)) }
                                        }
                                    }
                                }
                                (field_error(ACCENT_FIELD.0, message_for(ACCENT_FIELD)))
                            }
                        }
                        (preview())
                    }
                }
                footer {
                    // Back to what is stored.
                    button.btn data-variant="outline" type="reset" { "Cancel" }
                    button.btn type="submit" { "Save" }
                }
    };
    html! {
        (flash(saved.then_some("Your appearance was saved."), error))
        @if let Some(((_, id, label), message)) = bad {
            (error_summary(&[FieldError { id, label, message }]))
        }
        form method="post" action="/appearance" data-busy="Saving\u{2026}" data-appearance {
            input type="hidden" name="request_id" value=(fresh_request_id());
            (card("look-heading", "Look", None, "Only yours; other people keep their own", html! {}, choices))
        }
    }
}

/// `GET /appearance`: the form moved to Settings.
pub(super) async fn page() -> Redirect {
    Redirect::to(TAB_ADDRESS)
}

/// `GET /settings/appearance`: the form as a tab of Settings.
pub(super) async fn tab(
    store: &Store,
    principal: Principal,
    done: Option<&str>,
) -> Result<Response, ApiError> {
    let user = store
        .read(move |c| store_auth::get_user(c, principal.user_id))
        .await?;
    let outcome = match done {
        Some("saved") => Outcome::Saved,
        _ => Outcome::Shown,
    };
    Ok(no_store(html_response(
        StatusCode::OK,
        settings_view(&user, theme::current(), outcome),
    )))
}

#[derive(Deserialize)]
pub(super) struct SaveForm {
    theme: Option<String>,
    /// A form without it keeps what is stored.
    accent: Option<String>,
    request_id: Option<String>,
}

/// The buttons at the head of a board; each sends one of the two choices.
#[derive(Deserialize)]
pub(super) struct BoardForm {
    project: String,
    view: Option<String>,
    tasks: Option<String>,
    request_id: Option<String>,
}

pub(super) async fn save_board(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<BoardForm>,
) -> Result<Response, ApiError> {
    let user_id = principal.user_id;
    let back = format!("/p/{}", super::encode_component(&form.project));
    let digest: [&[u8]; 4] = [
        b"board-choice",
        form.project.as_bytes(),
        form.view.as_deref().unwrap_or_default().as_bytes(),
        form.tasks.as_deref().unwrap_or_default().as_bytes(),
    ];
    let (view, tasks) = (form.view.clone(), form.tasks.as_deref().map(|on| on == "1"));
    apply(
        &store,
        &principal,
        form.request_id.as_deref(),
        &digest,
        move |tx| {
            preferences::set_board(tx, now_millis(), user_id, view.as_deref(), tasks).map(|_| ())
        },
    )
    .await?;
    Ok(Redirect::to(&back).into_response())
}

pub(super) async fn save(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<SaveForm>,
) -> Result<Response, ApiError> {
    let user_id = principal.user_id;
    let wanted_theme = form.theme.unwrap_or_default();
    let accent = form.accent;
    let bad_field = if Theme::parse(&wanted_theme).is_none() {
        Some(THEME_FIELD)
    } else if accent
        .as_deref()
        .is_some_and(|a| Accent::parse(a).is_none())
    {
        Some(ACCENT_FIELD)
    } else {
        None
    };
    // An empty part stands for a field the form did not send; no choice is empty.
    let digest = [
        b"appearance".as_slice(),
        wanted_theme.as_bytes(),
        accent.as_deref().unwrap_or_default().as_bytes(),
    ];
    let (theme_value, accent_value) = (wanted_theme.clone(), accent.clone());
    let result = apply(
        &store,
        &principal,
        form.request_id.as_deref(),
        &digest,
        move |tx| {
            let change = AppearanceChange {
                theme: Some(&theme_value),
                accent: accent_value.as_deref(),
                glass: None,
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
            settings_view(&user, theme::current(), outcome),
        ));
    }
    // A repeated form changes nothing, so the cookies follow what is stored
    // and not what the form said.
    let stored = store
        .read(move |c| preferences::appearance(c, user_id))
        .await?;
    let mut response = Redirect::to(&format!("{TAB_ADDRESS}?done=saved")).into_response();
    for cookie in theme::cookies(stored) {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
    Ok(response)
}
