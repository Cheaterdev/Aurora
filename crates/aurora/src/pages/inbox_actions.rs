//! The inbox's forms: the actions on an item, giving it to a person and
//! putting it aside. Each action calls the store function the card, idea or
//! API already uses for it, with its permission checks, and adds the inbox's
//! history entry in the same transaction. Plain forms, so they work without
//! the script; a request id makes a repeat harmless.

use aurora_store::auth::Principal;
use aurora_store::comments;
use aurora_store::inbox::{Item, Kind, SubjectKind};
use aurora_store::inbox_triage;
use aurora_store::projects::Rejection;
use aurora_store::rusqlite::Transaction;
use aurora_store::{
    Store, StoreError, asked, confirmation, coordinator_model, now_millis, run_restart, runs,
    workflow_engine,
};
use axum::extract::State;
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use serde::Deserialize;

use super::contexts::{apply, normalize};
use super::inbox::{self, NOTHING_STARTED, Params};
use crate::routes::ApiError;

/// What an inline action does.
#[derive(Clone, Copy)]
enum Action {
    Confirm,
    SendBack,
    /// A comment on the card, which answers a run that needs a person, and
    /// the next run of the team that asked.
    Answer,
    ConfirmLink(i64),
    RejectLink(i64),
    Dismiss(i64),
    DismissRun(i64),
    /// Start the run that did not finish once more.
    TryAgain(i64),
    /// Accept or refuse a card the coordinator proposed.
    Proposal(bool),
}

impl Action {
    fn parse(form: &ActForm) -> Option<(SubjectKind, Action)> {
        let card = |action| Some((SubjectKind::Card, action));
        match (form.subject.as_str(), form.action.as_str()) {
            ("card", "confirm") => card(Action::Confirm),
            ("card", "send_back") => card(Action::SendBack),
            ("card", "answer") => card(Action::Answer),
            ("card", "confirm_link") => card(Action::ConfirmLink(form.firing?)),
            ("card", "reject_link") => card(Action::RejectLink(form.firing?)),
            ("card", "dismiss") => card(Action::Dismiss(form.firing?)),
            ("card", "dismiss_run") => card(Action::DismissRun(form.run?)),
            ("card", "try_again") => card(Action::TryAgain(form.run?)),
            ("card", "accept_proposal") => card(Action::Proposal(true)),
            ("card", "refuse_proposal") => card(Action::Proposal(false)),
            _ => None,
        }
    }

    /// The word in the history and in the page's notice.
    fn word(self) -> &'static str {
        match self {
            Action::Confirm => "confirmed",
            Action::SendBack => "sent_back",
            Action::Answer => "answered",
            Action::ConfirmLink(_) => "link_confirmed",
            Action::RejectLink(_) => "link_rejected",
            Action::Dismiss(_) => "dismissed",
            Action::DismissRun(_) => "run_dismissed",
            Action::TryAgain(_) => "tried_again",
            Action::Proposal(true) => "proposal_accepted",
            Action::Proposal(false) => "proposal_refused",
        }
    }

    /// The actions that need words from the person.
    fn needs_text(self) -> bool {
        matches!(self, Action::SendBack | Action::Answer)
    }

    /// Whether the item has the signal this action settles.
    fn fits(self, item: &Item) -> bool {
        let has = |kind: Kind| item.signals.iter().any(|s| s.kind == kind);
        let firing = |kind: Kind, id: i64| {
            item.signals
                .iter()
                .any(|s| s.kind == kind && s.firing_id == Some(id))
        };
        match self {
            Action::Confirm | Action::SendBack => has(Kind::Confirmation),
            Action::Answer => has(Kind::NeedsPerson),
            Action::ConfirmLink(id) | Action::RejectLink(id) => firing(Kind::LinkConfirmation, id),
            Action::Dismiss(id) => firing(Kind::WorkflowLimit, id),
            Action::DismissRun(id) => item.signals.iter().any(|s| {
                matches!(
                    s.kind,
                    Kind::NeedsPerson | Kind::RunFailed | Kind::CoordinatorQuestion
                ) && s.run_id == Some(id)
            }),
            Action::TryAgain(id) => item
                .signals
                .iter()
                .any(|s| s.kind == Kind::RunFailed && s.run_id == Some(id)),
            Action::Proposal(_) => has(Kind::CoordinatorProposal),
        }
    }

    /// The change itself, through the function the other pages use.
    fn perform(
        self,
        tx: &Transaction<'_>,
        by: &Principal,
        item: &Item,
        key: &str,
        number: i64,
        (chosen, text): (&[String], &str),
    ) -> Result<(), StoreError> {
        let now = now_millis();
        match self {
            Action::Confirm => confirmation::confirm(tx, now, by, key, number, None).map(drop),
            Action::SendBack => confirmation::send_back(tx, now, by, key, number, text).map(drop),
            Action::Answer => {
                let signal = item.signals.iter().find(|s| s.kind == Kind::NeedsPerson);
                let run = signal.and_then(|s| s.run_id);
                asked::answer_run(tx, now, by, key, number, run, chosen, text).map(drop)
            }
            Action::ConfirmLink(id) => workflow_engine::confirm(tx, now, by, key, id).map(drop),
            Action::RejectLink(id) => workflow_engine::reject(tx, now, by, key, id).map(drop),
            Action::Dismiss(id) => workflow_engine::dismiss(tx, now, by, key, id).map(drop),
            Action::DismissRun(id) => inbox_triage::dismiss_run(tx, now, by, key, number, id),
            Action::TryAgain(id) => run_restart::retry(tx, now, by, id),
            Action::Proposal(accepted) => {
                coordinator_model::decide(tx, now, by, key, number, accepted).map(drop)
            }
        }
    }
}

/// The page's filter, carried through a form as `filter_project` so the person
/// comes back to the same view.
struct Back {
    filter_project: String,
}

impl Back {
    fn of(filter_project: &str) -> Back {
        Back {
            filter_project: filter_project.to_string(),
        }
    }

    /// `/inbox` with the filter and what was done. Only values that need no
    /// escaping are carried; anything else is dropped.
    fn to(&self, done: &str) -> String {
        let mut url = format!("/inbox?done={done}");
        let project = self.filter_project.trim();
        if !project.is_empty()
            && project
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            url.push_str(&format!("&project={project}"));
        }
        url
    }

    fn params(&self) -> Params {
        Params::new(&self.filter_project)
    }
}

/// After a form: back to the inbox, or the inbox with what went wrong.
async fn answer(
    store: Store,
    principal: Principal,
    back: Back,
    result: Result<(), ApiError>,
    done: &str,
) -> Result<Response, ApiError> {
    match result {
        Ok(()) => Ok(Redirect::to(&back.to(done)).into_response()),
        Err(err) => {
            inbox::render(
                store,
                principal,
                back.params(),
                Some((err.status(), err.message().to_string())),
            )
            .await
        }
    }
}

fn bad(message: &str) -> ApiError {
    ApiError::from(StoreError::from(Rejection::Invalid(message.to_string())))
}

#[derive(Deserialize)]
pub(super) struct ActForm {
    project: String,
    subject: String,
    number: i64,
    action: String,
    firing: Option<i64>,
    proposal: Option<i64>,
    question: Option<i64>,
    run: Option<i64>,
    #[serde(default)]
    text: String,
    /// The ticked answers; a form cannot send one name twice.
    choice0: Option<String>,
    choice1: Option<String>,
    choice2: Option<String>,
    choice3: Option<String>,
    choice4: Option<String>,
    choice5: Option<String>,
    request_id: Option<String>,
    #[serde(default)]
    filter_project: String,
}

impl ActForm {
    fn chosen(&self) -> Vec<String> {
        [
            &self.choice0,
            &self.choice1,
            &self.choice2,
            &self.choice3,
            &self.choice4,
            &self.choice5,
        ]
        .into_iter()
        .flatten()
        .cloned()
        .collect()
    }
}

pub(super) async fn act(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<ActForm>,
) -> Result<Response, ApiError> {
    let back = Back::of(&form.filter_project);
    let Some((subject, action)) = Action::parse(&form) else {
        let result = Err(bad("this action is not one the inbox offers"));
        return answer(store, principal, back, result, "").await;
    };
    let text = normalize(&form.text).trim().to_string();
    let chosen = match action {
        Action::Answer => form.chosen(),
        _ => Vec::new(),
    };
    if action.needs_text() && text.is_empty() && chosen.is_empty() {
        let result = Err(bad(
            "write a few words first: they go to the card or initiative",
        ));
        return answer(store, principal, back, result, "").await;
    }
    let (key, number) = (form.project.trim().to_string(), form.number);
    let (card_key, card_text) = (key.clone(), text.clone());
    let fingerprint = serde_json::json!([
        key,
        subject.as_str(),
        number,
        form.action,
        form.firing,
        form.proposal,
        form.question,
        form.run,
        text,
        chosen
    ])
    .to_string();
    // What the history says was answered.
    let told = chosen
        .iter()
        .chain(Some(&text).filter(|text| !text.is_empty()))
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    let by = principal;
    let result = apply(
        &store,
        &principal,
        form.request_id.as_deref(),
        &[b"inbox-act", fingerprint.as_bytes()],
        move |tx| {
            let now = now_millis();
            // The entry first: it reads the item, which the action may resolve.
            let item =
                inbox_triage::record(tx, now, &by, &key, subject, number, action.word(), &told)?;
            if !action.fits(&item) {
                return Err(Rejection::Conflict(format!(
                    "{} no longer waits for this; the page shows what it waits for now",
                    item.label
                ))
                .into());
            }
            action.perform(tx, &by, &item, &key, number, (&chosen, &text))
        },
    )
    .await;
    let mut done = action.word().to_string();
    if matches!(action, Action::Answer)
        && result.is_ok()
        && !goes_on(&store, &card_key, number, card_text).await?
    {
        done = format!("{NOTHING_STARTED}&card={card_key}-{number}");
    }
    answer(store, principal, back, result, &done).await
}

/// Whether somebody takes the answered card up: a run of it waits or works, or
/// the answer names an agent, whose run the mention makes a moment later.
async fn goes_on(store: &Store, key: &str, number: i64, text: String) -> Result<bool, ApiError> {
    let key = key.to_string();
    let found = store
        .read(move |c| {
            Ok(runs::card_has_active(c, &key, number)? || comments::calls_agent(c, &key, &text)?)
        })
        .await?;
    Ok(found)
}

#[derive(Deserialize)]
pub(super) struct AssignForm {
    project: String,
    subject: String,
    number: i64,
    /// A user id, or empty for nobody.
    #[serde(default)]
    assignee: String,
    request_id: Option<String>,
    #[serde(default)]
    filter_project: String,
}

pub(super) async fn assign(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<AssignForm>,
) -> Result<Response, ApiError> {
    let back = Back::of(&form.filter_project);
    let Some(subject) = SubjectKind::parse(&form.subject) else {
        let result = Err(bad("an inbox item is about a card or an initiative"));
        return answer(store, principal, back, result, "").await;
    };
    let assignee = match form.assignee.trim() {
        "" => None,
        text => match text.parse::<i64>() {
            Ok(id) => Some(id),
            Err(_) => {
                let result = Err(bad("choose a team from the list"));
                return answer(store, principal, back, result, "").await;
            }
        },
    };
    let (key, number) = (form.project.trim().to_string(), form.number);
    let fingerprint = serde_json::json!([key, subject.as_str(), number, assignee]).to_string();
    let by = principal;
    let result = apply(
        &store,
        &principal,
        form.request_id.as_deref(),
        &[b"inbox-assign", fingerprint.as_bytes()],
        move |tx| {
            inbox_triage::assign(tx, now_millis(), &by, &key, subject, number, assignee).map(drop)
        },
    )
    .await;
    let done = if assignee.is_some() {
        "assigned"
    } else {
        "unassigned"
    };
    answer(store, principal, back, result, done).await
}

#[derive(Deserialize)]
pub(super) struct DeferForm {
    project: String,
    subject: String,
    number: i64,
    /// `YYYY-MM-DD`, or empty to bring the item back now.
    #[serde(default)]
    until: String,
    request_id: Option<String>,
    #[serde(default)]
    filter_project: String,
}

pub(super) async fn defer(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<DeferForm>,
) -> Result<Response, ApiError> {
    let back = Back::of(&form.filter_project);
    let Some(subject) = SubjectKind::parse(&form.subject) else {
        let result = Err(bad("an inbox item is about a card or an initiative"));
        return answer(store, principal, back, result, "").await;
    };
    let until = Some(form.until.trim().to_string()).filter(|day| !day.is_empty());
    let (key, number) = (form.project.trim().to_string(), form.number);
    let fingerprint = serde_json::json!([key, subject.as_str(), number, until]).to_string();
    let by = principal;
    let done = if until.is_some() {
        "deferred"
    } else {
        "undeferred"
    };
    let result = apply(
        &store,
        &principal,
        form.request_id.as_deref(),
        &[b"inbox-defer", fingerprint.as_bytes()],
        move |tx| {
            let day = until.as_deref();
            inbox_triage::defer(tx, now_millis(), &by, &key, subject, number, day).map(drop)
        },
    )
    .await;
    answer(store, principal, back, result, done).await
}
