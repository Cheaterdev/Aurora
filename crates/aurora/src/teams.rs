//! REST handlers for teams, and what REST and MCP share about them. The rules
//! live in `aurora_store::teams`.

use aurora_store::agents::NewAgent;
use aurora_store::auth::Principal;
use aurora_store::rusqlite::{Connection, Transaction};
use aurora_store::teams::{self, Duty, Named, NewHumanTeam, Team, TeamPatch};
use aurora_store::{Rejection, Store, StoreError, now_millis, team_base};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};

use crate::auth::Access;
use crate::idem;
use crate::routes::{ApiJson, ApiResult};

/// A card's fields with `assignee`, a team or user name, beside them in place
/// of `assignee_id`.
pub(crate) struct Assigning<T> {
    /// `Some(None)`: an explicit `null`.
    assignee: Option<Option<String>>,
    pub(crate) rest: T,
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for Assigning<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut fields = Map::deserialize(deserializer)?;
        let assignee = fields
            .remove("assignee")
            .map(serde_json::from_value)
            .transpose()
            .map_err(D::Error::custom)?;
        if assignee.is_some() && fields.contains_key("assignee_id") {
            return Err(D::Error::custom(
                "give only one of assignee_id and assignee",
            ));
        }
        let rest = serde_json::from_value(Value::Object(fields)).map_err(D::Error::custom)?;
        Ok(Assigning { assignee, rest })
    }
}

impl<T> Assigning<T> {
    /// The id the name stands for; `None` when no name was given.
    pub(crate) fn assignee_id(&self, conn: &Connection) -> Result<Option<Option<i64>>, StoreError> {
        match &self.assignee {
            None => Ok(None),
            Some(None) => Ok(Some(None)),
            Some(Some(name)) => Ok(Some(Some(teams::user_named(conn, name)?))),
        }
    }
}

/// The fields of a team of people, and of a change to any team.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    name: Option<String>,
    description: Option<String>,
    duty: Option<Duty>,
    /// People, by user id or name.
    members: Option<Vec<Named>>,
    /// Context ids.
    areas: Option<Vec<i64>>,
}

fn invalid(reason: impl Into<String>) -> StoreError {
    Rejection::Invalid(reason.into()).into()
}

fn parse<T: DeserializeOwned>(value: Value) -> Result<T, StoreError> {
    serde_json::from_value(value).map_err(|err| invalid(format!("invalid team: {err}")))
}

fn member_ids(conn: &Connection, members: Vec<Named>) -> Result<Vec<i64>, StoreError> {
    members
        .into_iter()
        .map(|member| match member {
            Named::Id(id) => Ok(id),
            Named::Name(name) => teams::user_named(conn, &name),
        })
        .collect()
}

/// Makes a team when `target` is `None`, of the `sort` the body says, else
/// changes that one. An agent team is made from the fields of an agent.
pub(crate) fn save(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    target: Option<&Named>,
    mut body: Map<String, Value>,
) -> Result<Team, StoreError> {
    // Before anything is looked up, so others learn no names from the answer.
    if !actor.is_owner() {
        return Err(Rejection::Forbidden("only the owner can manage teams".into()).into());
    }
    if let Some(target) = target {
        let id = teams::find(tx, target)?;
        let fields: Fields = parse(Value::Object(body))?;
        let patch = TeamPatch {
            name: fields.name,
            description: fields.description,
            duty: fields.duty,
            enabled: None,
            members: fields.members.map(|m| member_ids(tx, m)).transpose()?,
            areas: fields.areas,
        };
        return teams::update(tx, now, actor, id, patch);
    }
    match body.remove("sort").as_ref().and_then(Value::as_str) {
        Some("human") => {
            let fields: Fields = parse(Value::Object(body))?;
            let new = NewHumanTeam {
                name: fields.name.ok_or_else(|| invalid("a team needs a name"))?,
                description: fields.description.unwrap_or_default(),
                duty: fields.duty.unwrap_or_default(),
                members: member_ids(tx, fields.members.unwrap_or_default())?,
                areas: fields.areas.unwrap_or_default(),
            };
            teams::create_human(tx, now, actor, new)
        }
        Some("agent") => {
            let duty: Option<Duty> = body.remove("duty").map(parse).transpose()?;
            let areas: Option<Vec<i64>> = body.remove("areas").map(parse).transpose()?;
            let new: NewAgent = parse(Value::Object(body))?;
            teams::create_agent(
                tx,
                now,
                actor,
                new,
                duty.unwrap_or_default(),
                &areas.unwrap_or_default(),
            )
        }
        _ => Err(invalid("sort must be agent or human")),
    }
}

/// A restricted agent sees the areas of its own projects only.
pub(crate) fn scoped(mut team: Team, access: &Access) -> Team {
    if let Some(allowed) = access.allowed() {
        team.areas.retain(|area| allowed.contains(&area.project));
    }
    team
}

/// A path segment or argument: a user id, else a name.
fn named(text: String) -> Named {
    text.parse().map_or(Named::Name(text), Named::Id)
}

pub(crate) async fn list_teams(
    State(store): State<Store>,
    Extension(access): Extension<Access>,
) -> ApiResult<Response> {
    let list = store.read(teams::list).await?;
    let list: Vec<Team> = list.into_iter().map(|t| scoped(t, &access)).collect();
    Ok(Json(list).into_response())
}

pub(crate) async fn get_team(
    State(store): State<Store>,
    Extension(access): Extension<Access>,
    Path(team): Path<String>,
) -> ApiResult<Response> {
    let team = named(team);
    let found = store
        .read(move |c| teams::get(c, teams::find(c, &team)?))
        .await?;
    Ok(Json(scoped(found, &access)).into_response())
}

pub(crate) async fn create_team(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    ApiJson(body): ApiJson<Map<String, Value>>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        save(tx, now_millis(), &principal, None, body)
    })
    .await
}

/// The base to approve.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Approval {
    id: i64,
}

pub(crate) async fn get_base(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((project, team)): Path<(String, String)>,
) -> ApiResult<Response> {
    let team = named(team);
    let found = store
        .read(move |c| team_base::get(c, &actor, &project, &team))
        .await?;
    Ok(Json(found).into_response())
}

pub(crate) async fn get_base_message(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((project, team)): Path<(String, String)>,
) -> ApiResult<Response> {
    let team = named(team);
    let found = store
        .read(move |c| team_base::message(c, &actor, &project, &team))
        .await?;
    Ok(Json(found).into_response())
}

pub(crate) async fn approve_base(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((project, team)): Path<(String, String)>,
    ApiJson(body): ApiJson<Approval>,
) -> ApiResult<Response> {
    let team = named(team);
    idem::json(&store, StatusCode::OK, move |tx| {
        team_base::approve(tx, now_millis(), &actor, &project, &team, body.id)
    })
    .await
}

pub(crate) async fn drop_base(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((project, team, id)): Path<(String, String, i64)>,
) -> ApiResult<Response> {
    let team = named(team);
    idem::json(&store, StatusCode::OK, move |tx| {
        team_base::drop_base(tx, now_millis(), &actor, &project, &team, id)
    })
    .await
}

pub(crate) async fn update_team(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(runner): Extension<Option<crate::runner::Runner>>,
    Path(team): Path<String>,
    ApiJson(body): ApiJson<Map<String, Value>>,
) -> ApiResult<Response> {
    let team = named(team);
    let response = idem::json(&store, StatusCode::OK, move |tx| {
        save(tx, now_millis(), &principal, Some(&team), body)
    })
    .await?;
    // A changed area may free or hold queued runs.
    if let Some(runner) = &runner {
        runner.wake();
    }
    Ok(response)
}
