//! The Settings page: one address per tab (`/settings/network`,
//! `/settings/access`, ...), so links and the back button work without a
//! script. Every tab is the owner's except API keys, Teams, MCP and
//! Appearance, which every person opens (see `keys.rs`, `teams.rs`,
//! `mcp_setup.rs` and `appearance.rs`); on MCP only the owner may check the
//! connection. Workers is the old page inside the tab; its forms keep posting
//! to `/workers/...`. Network holds
//! the public address, which the owner can save or clear while the server
//! runs, and the start-up values that only a restart changes. Access shows
//! how people sign in and the rate limits; all of them are start flags, so it
//! only shows them. Users lists every user and adds agent users, which is all
//! the users API does. The rules live in `aurora_store::settings`.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use aurora_store::auth::{self as store_auth, Principal, Role, User};
use aurora_store::request_log::{RequestKey, Run};
use aurora_store::settings::PublicAddress;
use aurora_store::{Rejection, Store, StoreError, now_millis};
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use serde::Deserialize;

use super::artifact_settings::{self, ArtifactsTab};
use super::contexts::{apply, fresh_request_id};
use super::{PageResult, html_response, listing, not_found, ok, view};
use crate::routes::ApiError;
use crate::shield::{Limits, Peer, Shield};

/// What the server was started with that the Network tab shows; a restart
/// is the only way to change any of it.
#[derive(Debug, Clone, Copy, Default)]
pub struct ServerFacts {
    /// The address the server listens on; `None` when it is not known (a
    /// router built without a listener).
    pub listen: Option<SocketAddr>,
    /// This server does TLS itself.
    pub tls: bool,
    /// `X-Forwarded-For` is believed.
    pub trust_proxy: bool,
}

/// One tab: the address after `/settings/`, the name and the icon.
#[derive(Clone, Copy)]
pub struct Tab {
    pub id: &'static str,
    pub name: &'static str,
    pub icon: &'static str,
}

const fn tab(id: &'static str, name: &'static str, icon: &'static str) -> Tab {
    Tab { id, name, icon }
}

const ICON_GLOBE: &str =
    "M12 3a9 9 0 1 0 0 18 9 9 0 1 0 0-18z M3 12h18 M12 3c3 3 3 15 0 18 M12 3c-3 3-3 15 0 18";

/// The tabs in the order of the list, in groups.
const GROUPS: [(&str, [Tab; 3]); 3] = [
    (
        "Work",
        [
            tab("teams", "Teams", listing::ICON_PEOPLE),
            tab("workers", "Workers", super::shell::ICON_WORKERS),
            tab("artifacts", "Artifacts", super::view::ICON_ARCHIVE),
        ],
    ),
    (
        "People and access",
        [
            tab("users", "Users", listing::ICON_PEOPLE),
            tab("access", "Access", super::settings_parts::ICON_LOCK),
            tab("keys", "API keys", listing::ICON_KEY),
        ],
    ),
    (
        "This server",
        [
            tab("network", "Network", ICON_GLOBE),
            tab("mcp", "MCP", listing::ICON_PLUG),
            tab("appearance", "Appearance", listing::ICON_EYE),
        ],
    ),
];

/// The tab a person who is not the owner opens first: their own API keys.
pub const PEOPLE_TAB: &str = "keys";

/// The tabs every person may open. The rest are the owner's. A member's MCP
/// tab leaves out what only the owner may do; a member sees the teams but
/// cannot change them.
pub const PEOPLE_TABS: [&str; 4] = [PEOPLE_TAB, "teams", "mcp", "appearance"];

/// The groups of the list with the tabs this person may open.
pub fn visible_groups(owner: bool) -> impl Iterator<Item = (&'static str, Vec<Tab>)> {
    GROUPS.iter().filter_map(move |(group, tabs)| {
        let seen: Vec<Tab> = tabs
            .iter()
            .filter(|tab| owner || PEOPLE_TABS.contains(&tab.id))
            .copied()
            .collect();
        (!seen.is_empty()).then_some((*group, seen))
    })
}

pub fn tab_named(name: &str) -> Option<Tab> {
    GROUPS
        .iter()
        .flat_map(|(_, tabs)| tabs)
        .find(|tab| tab.id == name)
        .copied()
}

pub struct NetworkData {
    pub address: PublicAddress,
    pub facts: ServerFacts,
    /// What the owner typed when it was refused, to show it again.
    pub typed: Option<String>,
    pub error: Option<String>,
    pub notice: Option<&'static str>,
    pub request_id: String,
}

pub struct McpData {
    pub tools: Vec<crate::mcp::ToolInfo>,
    /// Where "Check connection" sends its request; `None` when it is not
    /// known.
    pub check_target: Option<String>,
    /// The result after the owner pressed "Check connection".
    pub checked: Option<super::mcp_check::Checked>,
    /// The owner may run the check; a member sees no check form.
    pub owner: bool,
    /// How apps are connected; see `mcp_setup::panel`.
    pub(super) setup: super::mcp_setup::Setup,
}

/// What the Access tab shows: the sign-in rules and rate limits the server
/// runs with. Every one is a start flag or fixed, so the tab only shows them.
pub struct AccessData {
    pub limits: Limits,
    /// Session cookies are `Secure` now (TLS here or an https public address).
    pub secure_cookies: bool,
    /// The server sends `Strict-Transport-Security`.
    pub hsts: bool,
    /// The window failed sign-ins are counted in, in minutes.
    pub signin_window_minutes: u64,
    /// How long an unused session lasts, in days.
    pub session_days: i64,
    pub min_password_chars: usize,
}

impl AccessData {
    fn of(shield: &Shield) -> AccessData {
        let settings = shield.settings();
        AccessData {
            limits: settings.limits,
            secure_cookies: shield.secure_cookies(),
            hsts: settings.hsts,
            signin_window_minutes: crate::shield::SIGNIN_WINDOW.as_secs() / 60,
            session_days: store_auth::SESSION_LIFETIME_MS / (24 * 60 * 60 * 1000),
            min_password_chars: store_auth::MIN_PASSWORD_CHARS,
        }
    }
}

pub struct UsersData {
    /// Every user, as `GET /api/v1/users` lists them.
    pub users: Vec<User>,
    /// How many keys each user has that still work, by user id.
    pub keys: BTreeMap<i64, i64>,
    /// What the owner typed when it was refused, to show it again.
    pub typed: Option<String>,
    pub error: Option<String>,
    pub notice: Option<&'static str>,
    pub request_id: String,
}

pub struct PageData {
    pub user: User,
    /// One of the first parts of [`TABS`].
    pub tab: &'static str,
    /// Only for the Network tab.
    pub network: Option<NetworkData>,
    /// Only for the Access tab.
    pub access: Option<AccessData>,
    /// Only for the Users tab.
    pub users: Option<UsersData>,
    /// Only for the MCP tab.
    pub mcp: Option<McpData>,
    /// Only for the Artifacts tab.
    pub(super) artifacts: Option<ArtifactsTab>,
}

fn notice_text(tab: &str, code: Option<&str>) -> Option<&'static str> {
    Some(match (tab, code?) {
        ("network", "saved") => "The public address was saved. It is used from now on.",
        ("network", "cleared") => "The public address was cleared.",
        ("users", "agent") => "The agent user was created. Give it a key in API keys.",
        _ => return None,
    })
}

/// The normal refusal page, inside the person's frame.
pub(super) async fn denied(store: &Store, principal: Principal) -> Response {
    let err = ApiError::from(StoreError::from(Rejection::Forbidden(
        "only the owner can change server settings".into(),
    )));
    let user = store
        .read(move |c| store_auth::get_user(c, principal.user_id))
        .await
        .ok();
    html_response(
        err.status(),
        view::message("Refused", err.message(), user.as_ref(), None),
    )
}

pub(super) async fn load(
    store: &Store,
    principal: Principal,
    tab: &'static str,
    facts: ServerFacts,
    done: Option<&str>,
) -> Result<PageData, StoreError> {
    let user = store
        .read(move |c| store_auth::get_user(c, principal.user_id))
        .await?;
    let network = (tab == "network").then(|| NetworkData {
        address: store.public_address(),
        facts,
        typed: None,
        error: None,
        notice: notice_text(tab, done),
        request_id: fresh_request_id(),
    });
    let users = if tab == "users" {
        let (users, keys) = store
            .read(|c| {
                // Nobody signs in as a team, so there is nothing to manage here.
                let mut users = store_auth::list_users(c)?;
                users.retain(|u| u.kind != "team");
                Ok((users, store_auth::active_key_counts(c)?))
            })
            .await?;
        Some(UsersData {
            users,
            keys,
            typed: None,
            error: None,
            notice: notice_text(tab, done),
            request_id: fresh_request_id(),
        })
    } else {
        None
    };
    let mcp = (tab == "mcp").then(|| McpData {
        tools: crate::mcp::offered_tools(),
        check_target: super::mcp_check::target(store.public_url().as_deref(), &facts),
        checked: None,
        owner: principal.is_owner(),
        setup: super::mcp_setup::Setup::default(),
    });
    let artifacts = match tab {
        "artifacts" => Some(artifact_settings::load(store, done).await?),
        _ => None,
    };
    Ok(PageData {
        artifacts,
        user,
        tab,
        network,
        access: None,
        users,
        mcp,
    })
}

fn facts_of(facts: Option<Extension<ServerFacts>>) -> ServerFacts {
    facts.map(|Extension(facts)| facts).unwrap_or_default()
}

/// `GET /settings`: the first tab this person may open; on a phone the list,
/// which the address ends in.
pub(super) async fn index(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
) -> Response {
    if principal.is_owner() {
        return Redirect::to("/settings/teams#sections").into_response();
    }
    if principal.role == Role::Agent {
        return denied(&store, principal).await;
    }
    Redirect::to(&format!("/settings/{PEOPLE_TAB}#sections")).into_response()
}

#[derive(Deserialize)]
pub(super) struct PageQuery {
    done: Option<String>,
}

/// `GET /settings/{tab}`.
#[allow(clippy::too_many_arguments)] // axum extractors, one per argument
pub(super) async fn page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    facts: Option<Extension<ServerFacts>>,
    Extension(program): Extension<super::WorkerProgram>,
    shield: Option<Extension<Arc<Shield>>>,
    peer: Option<Extension<ConnectInfo<Peer>>>,
    headers: HeaderMap,
    Path(tab): Path<String>,
    Query(query): Query<PageQuery>,
) -> PageResult {
    // The Agents tab is gone; agents are on Teams.
    if tab == "agents" {
        return Ok(Redirect::to("/settings/teams").into_response());
    }
    let Some(tab) = tab_named(&tab).map(|tab| tab.id) else {
        return Ok(not_found(None));
    };
    // The keys page keeps its own rules: members see their own keys, agents
    // are refused.
    if tab == PEOPLE_TAB {
        return super::keys::page(State(store), Extension(principal), query.done).await;
    }
    // Everyone's own appearance, with the rules of the Appearance page.
    if tab == "appearance" {
        return Ok(
            super::appearance::tab(&store, principal, query.done.as_deref())
                .await
                .unwrap_or_else(IntoResponse::into_response),
        );
    }
    // Members set up their own MCP clients; agents have no use for the page.
    let member_mcp = tab == "mcp" && principal.role == Role::Member;
    if !principal.is_owner() && !member_mcp {
        return Ok(denied(&store, principal).await);
    }
    if tab == "workers" {
        return super::workers::page(State(store), Extension(principal), &program, query.done)
            .await;
    }
    let facts = facts_of(facts);
    let done = query.done.as_deref();
    let mut data = load(&store, principal, tab, facts, done).await?;
    if let Some(mcp) = data.mcp.as_mut() {
        let local = super::mcp_setup::is_local(&principal, peer.as_ref(), &headers);
        mcp.setup =
            super::mcp_setup::load(&store, principal, &facts, local, &headers, done).await?;
    }
    if tab == "access" {
        data.access = Some(match shield {
            Some(Extension(shield)) => AccessData::of(&shield),
            None => AccessData::of(&Shield::default()),
        });
    }
    Ok(ok(super::settings_view::page(&data)))
}

#[derive(Deserialize)]
pub(super) struct NetworkForm {
    #[serde(default)]
    public_url: String,
    /// `save` or `clear`.
    #[serde(default)]
    action: String,
    #[serde(default)]
    request_id: String,
}

/// `POST /settings/network/public-address`: save or clear the public address. A refusal
/// shows the tab again with the reason under the field and what was typed.
pub(super) async fn save_network(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    facts: Option<Extension<ServerFacts>>,
    Form(form): Form<NetworkForm>,
) -> PageResult {
    if !principal.is_owner() {
        return Ok(denied(&store, principal).await);
    }
    let clear = form.action == "clear";
    let value = (!clear).then(|| form.public_url.clone());
    let request = match Some(form.request_id.as_str()).filter(|id| !id.is_empty()) {
        Some(id) => {
            let what: &[u8] = if clear { b"clear" } else { b"save" };
            match RequestKey::new(
                principal.user_id,
                id,
                &[b"settings-public-url", what, form.public_url.as_bytes()],
            ) {
                Ok(key) => Some(key),
                Err(rejection) => {
                    let err = ApiError::from(StoreError::from(rejection));
                    return refused(&store, principal, facts_of(facts), &form, err).await;
                }
            }
        }
        None => None,
    };
    match store.set_public_url(principal, value, request).await {
        Ok(Run::Fresh(_) | Run::Replayed(_)) => {
            let cleared = clear || form.public_url.trim().is_empty();
            let done = if cleared { "cleared" } else { "saved" };
            Ok(Redirect::to(&format!("/settings/network?done={done}")).into_response())
        }
        Err(err) => {
            refused(
                &store,
                principal,
                facts_of(facts),
                &form,
                ApiError::from(err),
            )
            .await
        }
    }
}

/// `POST /settings/mcp/check`: one request from this server to its own MCP
/// endpoint; the tab shows what came back. It changes nothing, so it takes
/// no request id.
pub(super) async fn check_mcp(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    facts: Option<Extension<ServerFacts>>,
    peer: Option<Extension<ConnectInfo<Peer>>>,
    headers: HeaderMap,
) -> PageResult {
    if !principal.is_owner() {
        return Ok(denied(&store, principal).await);
    }
    let facts = facts_of(facts);
    let mut data = load(&store, principal, "mcp", facts, None).await?;
    if let Some(mcp) = data.mcp.as_mut() {
        let local = super::mcp_setup::is_local(&principal, peer.as_ref(), &headers);
        mcp.setup =
            super::mcp_setup::load(&store, principal, &facts, local, &headers, None).await?;
        mcp.checked = Some(match mcp.check_target.clone() {
            Some(url) => super::mcp_check::check(url).await,
            None => super::mcp_check::Checked {
                url: String::new(),
                ok: false,
                text: "This server's own address is not known. Set the public address in Network and check again.".into(),
            },
        });
    }
    Ok(ok(super::settings_view::page(&data)))
}

#[derive(Deserialize)]
pub(super) struct AgentUserForm {
    #[serde(default)]
    name: String,
    #[serde(default)]
    request_id: String,
}

/// `POST /settings/users/agents`: add an agent user, the one kind of user the
/// API can add. A refusal shows the tab again with the reason under the field.
pub(super) async fn create_agent_user(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    facts: Option<Extension<ServerFacts>>,
    Form(form): Form<AgentUserForm>,
) -> PageResult {
    if !principal.is_owner() {
        return Ok(denied(&store, principal).await);
    }
    let name = form.name.clone();
    let result = apply(
        &store,
        &principal,
        Some(&form.request_id),
        &[b"create-agent-user", form.name.as_bytes()],
        move |tx| store_auth::create_agent_user(tx, now_millis(), &principal, &name).map(drop),
    )
    .await;
    let err = match result {
        Ok(()) => return Ok(Redirect::to("/settings/users?done=agent").into_response()),
        Err(err) => err,
    };
    let status = err.status();
    if status == StatusCode::FORBIDDEN {
        return Ok(denied(&store, principal).await);
    }
    let mut data = load(&store, principal, "users", facts_of(facts), None).await?;
    if let Some(users) = data.users.as_mut() {
        users.typed = Some(form.name);
        users.error = Some(capitalized(err.message()));
    }
    Ok(html_response(status, super::settings_view::page(&data)))
}

async fn refused(
    store: &Store,
    principal: Principal,
    facts: ServerFacts,
    form: &NetworkForm,
    err: ApiError,
) -> PageResult {
    let status = err.status();
    if status == StatusCode::FORBIDDEN {
        return Ok(denied(store, principal).await);
    }
    let mut data = load(store, principal, "network", facts, None).await?;
    if let Some(network) = data.network.as_mut() {
        network.typed = Some(form.public_url.clone());
        network.error = Some(capitalized(err.message()));
    }
    Ok(html_response(status, super::settings_view::page(&data)))
}

/// "the public address must ..." reads as a sentence on the page.
fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}
