//! The AI tool of a planning chat's team: whether it can run, what else a
//! person could use, and switching to what they pick.
//!
//! A tool is usable on this computer when its program is found, or on a
//! connected computer when a worker's tool check found it. Whether it is signed
//! in is not known.

use aurora_store::agents::{self, Agent, AgentPatch, PLACEMENT_SERVER, PLACEMENT_WORKER};
use aurora_store::auth::Principal;
use aurora_store::card_chats::{self, ChatDetail};
use aurora_store::rusqlite::{Connection, Transaction};
use aurora_store::workers::{self, ToolStatus};
use aurora_store::{Rejection, StoreError};

use crate::runner::{self, adapter};

/// One thing a person can pick.
pub(crate) struct Choice {
    /// `server` or `worker`, the tool and the model, joined by `/`.
    pub value: String,
    pub label: String,
}

/// Whether a program of this name can be started here.
pub(crate) fn on_this_computer(command: &str) -> bool {
    runner::resolve_command(
        command,
        std::env::var_os("PATH"),
        std::env::var("PATHEXT").ok(),
    )
    .is_ok()
}

/// The connected computers whose last check found the tool.
fn computers(conn: &Connection, tool: &str) -> Result<Vec<String>, StoreError> {
    let mut names = Vec::new();
    for worker in workers::list_workers(conn)? {
        if !worker.is_revoked()
            && workers::list_tools(conn, worker.id)?
                .iter()
                .any(|(found, _)| found.name == tool && found.status == ToolStatus::Ok)
        {
            names.push(worker.name);
        }
    }
    Ok(names)
}

fn choices(conn: &Connection, found: impl Fn(&str) -> bool) -> Result<Vec<Choice>, StoreError> {
    let mut here = Vec::new();
    let mut elsewhere = Vec::new();
    for adapter in adapter::offered() {
        let Some(offer) = &adapter.offer else {
            continue;
        };
        let name = adapter.name;
        let on_server = found(offer.program);
        let workers = computers(conn, name)?;
        for (model, word) in offer.models {
            if on_server {
                here.push(Choice {
                    value: format!("{PLACEMENT_SERVER}/{name}/{model}"),
                    label: format!("{}, {word}", offer.label),
                });
            }
            if !workers.is_empty() {
                elsewhere.push(Choice {
                    value: format!("{PLACEMENT_WORKER}/{name}/{model}"),
                    label: format!("{}, {word} on {}", offer.label, workers.join(" or ")),
                });
            }
        }
    }
    here.append(&mut elsewhere);
    Ok(here)
}

fn usable(
    conn: &Connection,
    team: &Agent,
    found: impl Fn(&str) -> bool,
) -> Result<bool, StoreError> {
    if team.placement == PLACEMENT_WORKER {
        return Ok(match &team.tool {
            Some(tool) => !computers(conn, tool)?.is_empty(),
            None => false,
        });
    }
    Ok(team
        .private
        .as_ref()
        .is_some_and(|private| found(&private.command)))
}

/// `None` when the chat's team has a tool it can run; else what to pick from,
/// which can be nothing.
pub(crate) fn missing(conn: &Connection, team: i64) -> Result<Option<Vec<Choice>>, StoreError> {
    if usable(conn, &agents::agent_config(conn, team)?, on_this_computer)? {
        return Ok(None);
    }
    choices(conn, on_this_computer).map(Some)
}

/// Sets the tool of the team of the person's planning chat to one of
/// [`missing`]'s choices. Only the owner changes a team.
pub(crate) fn choose(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    chat_id: i64,
    choice: &str,
) -> Result<ChatDetail, StoreError> {
    let detail = card_chats::detail(tx, actor.user_id, chat_id)?;
    let refused = |why: &str| StoreError::from(Rejection::Invalid(why.to_string()));
    if !detail.plans {
        return Err(refused("this team does not plan"));
    }
    set(tx, now, actor, detail.chat.agent_id, choice)?;
    card_chats::detail(tx, actor.user_id, chat_id)
}

/// Sets the tool of the team `agent` to one of [`missing`]'s choices. Only the
/// owner changes a team.
pub(crate) fn set(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    agent: i64,
    choice: &str,
) -> Result<(), StoreError> {
    let refused = |why: &str| StoreError::from(Rejection::Invalid(why.to_string()));
    if !choices(tx, on_this_computer)?
        .iter()
        .any(|offered| offered.value == choice)
    {
        return Err(refused("this AI tool is not available any more"));
    }
    let mut parts = choice.splitn(3, '/');
    let (Some(placement), Some(name), Some(model)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(refused("unknown AI tool"));
    };
    let Some(adapter) = adapter::by_tool(name) else {
        return Err(refused("unknown AI tool"));
    };
    let Some(offer) = &adapter.offer else {
        return Err(refused("unknown AI tool"));
    };
    let team = agents::agent_config(tx, agent)?;
    let current = team
        .private
        .as_ref()
        .filter(|private| {
            adapter::for_agent(team.tool.as_deref(), &private.command)
                .is_some_and(|runs| runs.name == adapter.name)
        })
        .map(|private| (private.args.as_slice(), private.model.as_deref()));
    let args = (offer.args)(current, model).map_err(|why| refused(&why))?;
    let patch = AgentPatch {
        command: Some(offer.program.to_string()),
        args: Some(args),
        model: Some(Some(model.to_string())),
        placement: Some(placement.to_string()),
        tool: Some(Some(adapter.name.to_string())),
        ..AgentPatch::default()
    };
    agents::update_agent(tx, now, actor, team.id, patch)?;
    Ok(())
}
