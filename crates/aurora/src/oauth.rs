//! Browser sign-in for MCP clients: OAuth 2.1 with PKCE, as the MCP
//! authorization specification asks for it. The person is asked on
//! `/oauth/authorize` (`pages::mcp_allow`); this module holds what the client
//! itself calls: the metadata, `POST /oauth/register`, `/oauth/token` and
//! `/oauth/revoke`.
//!
//! * The access token is an ordinary API key of the person who allowed it, so
//!   it is listed, limited and revoked like every other key. It does not
//!   expire and there is no refresh token.
//! * A client is only ever sent back to its own machine (a loopback `http`
//!   address), so a registration has nothing to remember: the client id just
//!   carries the name the client gave.
//! * A code lives in memory for a minute and works once. A restart in that
//!   minute means signing in again.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use aurora_store::auth::{self as store_auth, Principal, Scope};
use aurora_store::{Store, StoreError, now_millis};
use axum::extract::State;
use axum::extract::rejection::FormRejection;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Form, Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::auth::no_store;
use crate::pages::ServerFacts;
use crate::shield::Guard;

const CODE_LIFETIME: Duration = Duration::from_secs(60);
const MAX_CODES: usize = 1000;
const MAX_CLIENT_NAME: usize = 60;
const MAX_REDIRECT: usize = 500;
const CLIENT_PREFIX: &str = "app-";
const RESOURCE_METADATA: &str = "/.well-known/oauth-protected-resource";
/// Ends the name of every key a sign-in made.
const SIGNED_IN: &str = ", signed in";

pub(crate) fn router() -> Router<Store> {
    Router::new()
        .route(RESOURCE_METADATA, get(resource_metadata))
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(resource_metadata),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(server_metadata),
        )
        .route("/oauth/register", post(register))
        .route("/oauth/token", post(token))
        .route("/oauth/revoke", post(revoke))
}

// ---- addresses ----

fn plain(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._:[]".contains(&b))
}

/// The address the caller used for this server. A client compares the
/// metadata with the address it was given, so this follows the request; the
/// public address answers for itself and for whatever a proxy passes on.
pub(crate) fn address(store: &Store, headers: &HeaderMap, facts: Option<&ServerFacts>) -> String {
    let public = store
        .public_url()
        .map(|url| url.trim_end_matches('/').to_string());
    let host = headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .filter(|host| plain(host));
    let forwarded = headers.contains_key("x-forwarded-for")
        || headers.contains_key("x-forwarded-host")
        || headers.contains_key("forwarded");
    if let Some(public) = public {
        let own = public
            .split_once("://")
            .and_then(|(_, rest)| rest.split('/').next())
            .is_some_and(|authority| host.is_some_and(|host| host.eq_ignore_ascii_case(authority)));
        if own || forwarded || host.is_none() {
            return public;
        }
    }
    let https = facts.is_some_and(|facts| {
        facts.tls
            || (facts.trust_proxy
                && headers
                    .get("x-forwarded-proto")
                    .is_some_and(|proto| proto.as_bytes().eq_ignore_ascii_case(b"https")))
    });
    let scheme = if https { "https" } else { "http" };
    format!("{scheme}://{}", host.unwrap_or("127.0.0.1:8787"))
}

/// Whether clients agree to sign in at `address`: they send credentials only
/// over https or to their own machine.
pub(crate) fn can_sign_in(address: &str) -> bool {
    address.starts_with("https://") || is_loopback(address)
}

fn is_loopback(url: &str) -> bool {
    let Ok(uri) = url.parse::<Uri>() else {
        return false;
    };
    uri.scheme_str() == Some("http")
        && uri
            .authority()
            .is_some_and(|authority| !authority.as_str().contains('@'))
        && matches!(uri.host(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

/// A place a person may be sent back to: this same machine and nothing else.
fn is_redirect(url: &str) -> bool {
    url.len() <= MAX_REDIRECT
        && url.bytes().all(|b| b.is_ascii_graphic())
        && !url.contains(['#', '"', '\'', '<', '>', '\\'])
        && is_loopback(url)
}

/// The `WWW-Authenticate` value of a refused MCP request, which tells a
/// client where to sign in.
pub(crate) fn challenge(address: &str) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "Bearer resource_metadata=\"{address}{RESOURCE_METADATA}\""
    ))
    .unwrap_or_else(|_| HeaderValue::from_static("Bearer"))
}

async fn resource_metadata(
    State(store): State<Store>,
    facts: Option<Extension<ServerFacts>>,
    headers: HeaderMap,
) -> Response {
    let address = address(&store, &headers, facts.as_deref());
    no_store(
        Json(json!({
            "resource": format!("{address}/mcp"),
            "resource_name": "Aurora",
            "authorization_servers": [address],
            "bearer_methods_supported": ["header"],
        }))
        .into_response(),
    )
}

async fn server_metadata(
    State(store): State<Store>,
    facts: Option<Extension<ServerFacts>>,
    headers: HeaderMap,
) -> Response {
    let address = address(&store, &headers, facts.as_deref());
    no_store(
        Json(json!({
            "issuer": address,
            "authorization_endpoint": format!("{address}/oauth/authorize"),
            "token_endpoint": format!("{address}/oauth/token"),
            "registration_endpoint": format!("{address}/oauth/register"),
            "revocation_endpoint": format!("{address}/oauth/revoke"),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"],
            "revocation_endpoint_auth_methods_supported": ["none"],
        }))
        .into_response(),
    )
}

fn refusal(status: StatusCode, error: &str, why: &str) -> Response {
    no_store(
        (
            status,
            Json(json!({"error": error, "error_description": why})),
        )
            .into_response(),
    )
}

fn bad(error: &str, why: &str) -> Response {
    refusal(StatusCode::BAD_REQUEST, error, why)
}

/// These calls carry no credentials, so they count against the address.
fn throttled(guard: &Guard) -> Option<Response> {
    let wait = guard.shield.check_api(guard.ip, None).err()?;
    let mut response = refusal(
        StatusCode::TOO_MANY_REQUESTS,
        "temporarily_unavailable",
        "too many requests; slow down and retry later",
    );
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, wait.retry_after_secs.into());
    Some(response)
}

// ---- registration ----

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn client_id(name: &str) -> String {
    let short: String = name.chars().take(MAX_CLIENT_NAME).collect();
    format!("{CLIENT_PREFIX}{}", hex(short.as_bytes()))
}

/// The name in a client id, as shown to the person: what the client calls
/// itself, without the "(server name)" some add. `None` when this server
/// cannot have made the id.
pub(crate) fn client_name(id: &str) -> Option<String> {
    let digits = id.strip_prefix(CLIENT_PREFIX)?;
    if digits.len() > MAX_CLIENT_NAME * 8 || !digits.len().is_multiple_of(2) {
        return None;
    }
    let digits = digits
        .chars()
        .map(|digit| digit.to_digit(16).and_then(|n| u8::try_from(n).ok()))
        .collect::<Option<Vec<u8>>>()?;
    let bytes = digits
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| pair[0] << 4 | pair[1])
        .collect();
    let text = String::from_utf8(bytes).ok()?;
    let name = text.split(" (").next().unwrap_or_default().trim();
    if name.is_empty() || name.chars().any(char::is_control) {
        return Some("An app".into());
    }
    Some(name.to_string())
}

async fn register(guard: Guard, body: Option<Json<Value>>) -> Response {
    if let Some(wait) = throttled(&guard) {
        return wait;
    }
    let Some(Json(asked)) = body else {
        return bad("invalid_client_metadata", "expected a JSON object");
    };
    // A client may also name addresses on the web; those are never used.
    let redirects: Vec<&str> = asked
        .get("redirect_uris")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|url| is_redirect(url))
        .collect();
    if redirects.is_empty() {
        return bad(
            "invalid_redirect_uri",
            "a client is sent back only to an http address on its own machine (localhost)",
        );
    }
    let name = asked
        .get("client_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let answer = json!({
        "client_id": client_id(name),
        "client_name": name,
        "redirect_uris": redirects,
        "grant_types": ["authorization_code"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    no_store((StatusCode::CREATED, Json(answer)).into_response())
}

// ---- asking the person ----

/// What a client asks for when it opens the browser.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Ask {
    #[serde(default)]
    pub response_type: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub redirect_uri: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub code_challenge: String,
    #[serde(default)]
    pub code_challenge_method: String,
}

impl Ask {
    /// The client's name, or why the request cannot be trusted. Nobody is
    /// sent anywhere for a request that fails here.
    pub fn check(&self) -> Result<String, &'static str> {
        let name = client_name(&self.client_id).ok_or("The app is not known here.")?;
        if !is_redirect(&self.redirect_uri) {
            return Err("The app wants the answer sent to another computer.");
        }
        if self.response_type != "code"
            || self.code_challenge_method != "S256"
            || self.code_challenge.len() != 43
        {
            return Err("The app uses a way to sign in that Aurora does not offer.");
        }
        Ok(name)
    }

    fn back(&self, result: &str) -> String {
        let join = if self.redirect_uri.contains('?') {
            '&'
        } else {
            '?'
        };
        let state = if self.state.is_empty() {
            String::new()
        } else {
            format!("&state={}", crate::pages::encode_component(&self.state))
        };
        format!("{}{join}{result}{state}", self.redirect_uri)
    }

    pub fn refused(&self) -> String {
        self.back("error=access_denied")
    }

    /// Where to send the person after they allowed it.
    pub fn allowed(&self, principal: Principal, scope: Scope) -> Result<String, StoreError> {
        let code = store_auth::random_secret()?;
        let grant = Grant {
            principal,
            scope,
            ask: self.clone(),
            until: Instant::now() + CODE_LIFETIME,
        };
        let back = self.back(&format!("code={code}"));
        let mut codes = CODES.lock().unwrap_or_else(PoisonError::into_inner);
        let codes = codes.get_or_insert_default();
        let now = Instant::now();
        codes.retain(|_, grant| grant.until > now);
        if codes.len() >= MAX_CODES {
            return Err(aurora_store::Rejection::Conflict(
                "too many sign-ins at once; try again in a minute".into(),
            )
            .into());
        }
        codes.insert(code, grant);
        Ok(back)
    }
}

struct Grant {
    principal: Principal,
    scope: Scope,
    ask: Ask,
    until: Instant,
}

static CODES: Mutex<Option<HashMap<String, Grant>>> = Mutex::new(None);

fn take(code: &str) -> Option<Grant> {
    let mut codes = CODES.lock().unwrap_or_else(PoisonError::into_inner);
    codes
        .as_mut()?
        .remove(code)
        .filter(|grant| grant.until > Instant::now())
}

// ---- tokens ----

/// The PKCE check: base64url without padding of the SHA-256 of the verifier.
fn challenge_of(verifier: &str) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let hash = Sha256::digest(verifier.as_bytes());
    let mut out = String::with_capacity(43);
    for chunk in hash.chunks(3) {
        let word = chunk.iter().enumerate().fold(0_u32, |word, (at, byte)| {
            word | u32::from(*byte) << (16 - 8 * at)
        });
        for digit in 0..=chunk.len() {
            let index = (word >> (18 - 6 * digit)) & 63;
            out.push(char::from(DIGITS[index as usize]));
        }
    }
    out
}

#[derive(Deserialize)]
struct TokenForm {
    #[serde(default)]
    grant_type: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    redirect_uri: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    code_verifier: String,
}

pub(crate) fn key_name(client: &str) -> String {
    format!("{client}{SIGNED_IN}")
}

async fn token(
    State(store): State<Store>,
    guard: Guard,
    form: Result<Form<TokenForm>, FormRejection>,
) -> Response {
    if let Some(wait) = throttled(&guard) {
        return wait;
    }
    let Ok(Form(form)) = form else {
        return bad("invalid_request", "expected a form");
    };
    if form.grant_type != "authorization_code" {
        return bad(
            "unsupported_grant_type",
            "only authorization_code is offered",
        );
    }
    // Taken before the checks: a code gets one try.
    let Some(grant) = take(&form.code) else {
        return bad("invalid_grant", "the code is unknown, used or too old");
    };
    let name = client_name(&grant.ask.client_id);
    let same = form.client_id == grant.ask.client_id
        && form.redirect_uri == grant.ask.redirect_uri
        && challenge_of(&form.code_verifier) == grant.ask.code_challenge;
    let (true, Some(name)) = (same, name) else {
        return bad("invalid_grant", "the code belongs to another sign-in");
    };
    let Grant {
        principal, scope, ..
    } = grant;
    let made = store
        .write(move |tx| {
            store_auth::create_key(
                tx,
                now_millis(),
                &principal,
                principal.user_id,
                &key_name(&name),
                scope,
            )
        })
        .await;
    match made {
        Ok(made) => no_store(
            Json(json!({
                "access_token": made.key,
                "token_type": "Bearer",
                "scope": scope.as_str(),
            }))
            .into_response(),
        ),
        Err(StoreError::Rejected(_)) => {
            bad("invalid_grant", "this person can no longer make a key")
        }
        Err(err) => {
            tracing::error!(error = %err, "a sign-in could not be finished");
            refusal(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "the sign-in could not be saved",
            )
        }
    }
}

#[derive(Deserialize)]
struct RevokeForm {
    #[serde(default)]
    token: String,
}

/// Signing out at the client ends the key. Only a key a sign-in made: a
/// person's other keys are not a client's to end. Any other token gets the
/// same empty answer.
async fn revoke(
    State(store): State<Store>,
    guard: Guard,
    form: Result<Form<RevokeForm>, FormRejection>,
) -> Response {
    if let Some(wait) = throttled(&guard) {
        return wait;
    }
    let Ok(Form(form)) = form else {
        return bad("invalid_request", "expected a form");
    };
    let done = store
        .write(move |tx| {
            let now = now_millis();
            let Some(found) = store_auth::authenticate_key(tx, now, &form.token)? else {
                return Ok(());
            };
            if let Some(key) = store_auth::key_of_secret(tx, &form.token)?
                && key.name.ends_with(SIGNED_IN)
            {
                store_auth::revoke_key(tx, now, &found.principal, key.id)?;
            }
            Ok(())
        })
        .await;
    match done {
        Ok(()) => StatusCode::OK.into_response(),
        Err(err) => {
            tracing::error!(error = %err, "a sign-in could not be ended");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_challenge_matches_the_example_of_the_standard() {
        // RFC 7636, appendix B.
        assert_eq!(
            challenge_of("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn a_client_id_carries_the_name() {
        let name = |text: &str| client_name(&client_id(text));
        assert_eq!(name("Claude Code (aurora)").as_deref(), Some("Claude Code"));
        assert_eq!(name("Клієнт").as_deref(), Some("Клієнт"));
        assert_eq!(name("").as_deref(), Some("An app"));
        assert_eq!(client_name("app-zz"), None);
        assert_eq!(client_name("other"), None);
        let long = "й".repeat(200);
        assert_eq!(name(&long).map(|n| n.chars().count()), Some(60));
    }

    #[test]
    fn answers_go_only_to_the_same_machine() {
        for good in [
            "http://localhost:4567/callback",
            "http://127.0.0.1:1/x?y=z",
            "http://[::1]:80/",
        ] {
            assert!(is_redirect(good), "{good}");
        }
        for bad in [
            "https://localhost/callback",
            "http://localhost.evil.example/callback",
            "http://localhost@evil.example/",
            "http://evil.example/callback",
            "javascript:alert(1)",
            "http://localhost/#part",
            "http://localhost/a b",
            "/callback",
            "",
        ] {
            assert!(!is_redirect(bad), "{bad}");
        }
    }

    #[test]
    fn sign_in_needs_https_or_the_same_machine() {
        assert!(can_sign_in("https://aurora.example"));
        assert!(can_sign_in("http://localhost:8787"));
        assert!(!can_sign_in("http://192.0.2.1:8787"));
    }
}
