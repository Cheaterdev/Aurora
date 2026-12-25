//! `/oauth/authorize`: "Allow Claude Code to use Aurora?", the one question
//! of the browser sign-in (see `crate::oauth`). A person who is not signed in
//! signs in first and comes back here.

use aurora_store::auth::{self as store_auth, Principal, Role, Scope, User};
use aurora_store::{Store, StoreError};
use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::{Extension, Form};
use maud::{Markup, html};
use serde::Deserialize;

use super::runs_view::ICON_CHECK;
use super::view::{Frame, layout};
use super::{PageResult, html_response, listing, ok, shell, view};
use crate::oauth::Ask;

async fn person(store: &Store, principal: Principal) -> Result<User, StoreError> {
    store
        .read(move |c| store_auth::get_user(c, principal.user_id))
        .await
}

fn refused(user: &User, status: StatusCode, why: &str) -> Response {
    html_response(
        status,
        view::message("This app cannot sign in", why, Some(user), None),
    )
}

/// Why this person cannot answer the question, if so.
fn check(principal: Principal, ask: &Ask) -> Result<String, (StatusCode, &'static str)> {
    if principal.role == Role::Agent {
        return Err((StatusCode::FORBIDDEN, "Only a person can allow an app."));
    }
    ask.check().map_err(|why| (StatusCode::BAD_REQUEST, why))
}

pub(super) async fn page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Query(ask): Query<Ask>,
) -> PageResult {
    let user = person(&store, principal).await?;
    Ok(match check(principal, &ask) {
        Ok(name) => ok(question(&user, &name, &ask)),
        Err((status, why)) => refused(&user, status, why),
    })
}

fn card(user: &User, title: &str, inner: Markup) -> Markup {
    let mut frame = Frame::new(title, "oauth");
    frame.user = Some(user);
    layout(
        &frame,
        html! {
            section.card.mcp-allow aria-labelledby="allow-title" {
                section {
                    (listing::tile(4, listing::ICON_TERMINAL))
                    h1 #allow-title { (title) }
                    (inner)
                }
            }
        },
    )
}

fn question(user: &User, name: &str, ask: &Ask) -> Markup {
    let title = format!("Allow {name} to use Aurora?");
    card(
        user,
        &title,
        html! {
            p {
                "It will work here as " strong { (user.name) }
                ", in every project you can open. You can end it at any time in "
                a href="/settings/keys" { "API keys" } "."
            }
            form method="post" action="/oauth/authorize" data-busy="One moment\u{2026}" {
                input type="hidden" name="response_type" value=(ask.response_type);
                input type="hidden" name="client_id" value=(ask.client_id);
                input type="hidden" name="redirect_uri" value=(ask.redirect_uri);
                input type="hidden" name="state" value=(ask.state);
                input type="hidden" name="code_challenge" value=(ask.code_challenge);
                input type="hidden" name="code_challenge_method" value=(ask.code_challenge_method);
                label.mcp-read-only {
                    input.input type="checkbox" role="switch" name="read_only" value="yes";
                    "Read only"
                }
                div.mcp-acts {
                    button.btn type="submit" name="answer" value="cancel" data-variant="outline" { "Cancel" }
                    button.btn type="submit" name="answer" value="allow" {
                        (shell::icon(ICON_CHECK)) "Allow"
                    }
                }
            }
        },
    )
}

#[derive(Deserialize)]
pub(super) struct Answer {
    #[serde(flatten)]
    ask: Ask,
    #[serde(default)]
    answer: String,
    read_only: Option<String>,
}

pub(super) async fn answer(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<Answer>,
) -> PageResult {
    let user = person(&store, principal).await?;
    let name = match check(principal, &form.ask) {
        Ok(name) => name,
        Err((status, why)) => return Ok(refused(&user, status, why)),
    };
    let allowed = form.answer == "allow";
    let to = if allowed {
        let scope = if form.read_only.is_some() {
            Scope::Read
        } else {
            Scope::Write
        };
        form.ask.allowed(principal, scope)?
    } else {
        form.ask.refused()
    };
    let title = if allowed {
        format!("{name} may use Aurora")
    } else {
        "Not allowed".to_string()
    };
    let mut response = ok(card(
        &user,
        &title,
        html! {
            p { "Going back to " (name) "\u{2026} " a href=(to) { "Continue" } " if nothing happens." }
        },
    ));
    // Not a redirect: the page's security policy (`form-action`) stops a form
    // from ending at another address, and the app listens on its own port.
    if let Ok(value) = HeaderValue::from_str(&format!("0; url={to}")) {
        response.headers_mut().insert(header::REFRESH, value);
    }
    Ok(response)
}
