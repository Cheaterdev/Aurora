//! What each page needs from the store, read in one go on a read-only connection.

use std::collections::HashMap;

use aurora_store::agents::{self, Agent};
use aurora_store::auth::{self, ApiKey, Principal, User};
use aurora_store::comments::{self, Comment};
use aurora_store::cycles::{self, Cycle};
use aurora_store::dashboard::{self, Dashboard};
use aurora_store::documents::{self, DocumentDetail, DocumentSummary, Revision, RevisionSummary};
use aurora_store::events::{self, Event};
use aurora_store::initiatives::{self, Initiative, InitiativeDetail, InitiativeView};
use aurora_store::issues::{self, Issue, IssueDetail, IssueFilter};
use aurora_store::links::{self, Blocker};
use aurora_store::plans;
use aurora_store::projects::{self, Column, IssueType, Label, Project};
use aurora_store::prompt::{self, PromptTemplate, TemplateSource, VariableInfo};
use aurora_store::questions::{self, CardQuestions};
use aurora_store::run_list;
use aurora_store::runs::{self, Run, RunDetail, RunFilter, RunStatus, UsageTotals};
use aurora_store::rusqlite::Connection;
use aurora_store::search::{self, Kind, SearchQuery, SearchResults};
use aurora_store::{Rejection, StoreError, now_millis};
use axum::http::StatusCode;

use super::team_picker::Teams;

/// How many log entries the issue page shows.
const ACTIVITY_LIMIT: i64 = 100;

pub struct HomeData {
    pub user: User,
    pub projects: Vec<Project>,
    /// By project id; a project with nothing in it has no entry.
    pub overviews: HashMap<i64, projects::ProjectOverview>,
}

pub struct BoardData {
    pub teams: Teams,
    pub user: User,
    pub project: Project,
    pub columns: Vec<Column>,
    pub issues: Vec<Issue>,
    pub types: Vec<IssueType>,
    pub labels: Vec<Label>,
    pub users: Vec<User>,
    pub initiatives: Vec<Initiative>,
    pub cycles: Vec<Cycle>,
    /// Open blockers of the blocked issues, by issue id.
    pub blockers: HashMap<i64, Vec<Blocker>>,
    /// What the cards stopped at a workflow limit wait for, by issue number.
    pub limit_stops: HashMap<i64, Vec<String>>,
    /// Where the cards stand with triage, by issue number.
    pub triage: HashMap<i64, aurora_store::intake::TriageStatus>,
    /// The ids of the cards with an open removal request.
    pub removals: std::collections::BTreeSet<i64>,
    /// The pinned coordinator notes, if any.
    pub notes: aurora_store::notes::NotesInfo,
    /// The runs that are running now, newest first.
    pub running: Vec<Run>,
    /// The server's time, which the elapsed times of the running runs count from.
    pub now: i64,
    /// Read before the rest, so a stream started after it misses nothing.
    pub last_event: i64,
}

pub struct IssueData {
    pub teams: Teams,
    /// What a member's own agent is told, when a human team holds the card.
    pub brief: Option<String>,
    /// To name the area a card of a human team kept.
    pub contexts: Vec<aurora_store::project_contexts::ProjectContext>,
    pub user: User,
    pub project: Project,
    pub detail: IssueDetail,
    pub parent_title: Option<String>,
    pub columns: Vec<Column>,
    pub types: Vec<IssueType>,
    pub labels: Vec<Label>,
    pub users: Vec<User>,
    pub initiatives: Vec<Initiative>,
    pub cycles: Vec<Cycle>,
    /// The closed cycles that hold the card.
    pub earlier_cycles: Vec<i64>,
    pub activity: Vec<Event>,
    pub comments: Vec<Comment>,
    pub questions: CardQuestions,
    pub runs: Vec<Run>,
    pub usage: UsageTotals,
    pub areas: aurora_store::areas::IssueAreaCheck,
    /// The worker and folder of the run the areas check names, when it ran
    /// on a worker: the merge hint says where the branch is.
    pub areas_copy: Option<aurora_store::remote_runs::RemoteCopy>,
    /// The task's change can be integrated from its Changes tab.
    pub integrates_here: bool,
    ///The workflow (if it still exists) and node that created the card.
    pub created_by_workflow: Option<(Option<String>, String)>,
    /// Workflow links on the card that wait for a person.
    pub waiting_links: Vec<aurora_store::workflow_engine::Firing>,
    /// Limit stops on the card that wait for a person.
    pub limit_markers: Vec<aurora_store::workflow_engine::Firing>,
    /// Every block the execution gates hold on the card now.
    pub blocks: Vec<aurora_store::why_blocked::ActiveBlock>,
    /// Runs a workflow is still to start on the card.
    pub upcoming: Vec<aurora_store::workflow_engine::Upcoming>,
    /// Where the task stands with validation.
    pub validation: aurora_store::validation_gate::Validation,
    /// `confirmed`, `rejected`, `gone`, `dismissed` or `unmarked`, right after
    /// a person decided.
    pub link_answer: Option<String>,
    /// How many revisions the card's change has.
    pub revisions: usize,
    pub last_event: i64,
    /// Shown on the Artifacts tab.
    pub artifact_count: i64,
}

/// How many runs the issue page lists.
const ISSUE_RUNS: i64 = 10;

pub struct RunsData {
    pub project: String,
    pub runs: Vec<Run>,
    pub usage: UsageTotals,
}

pub fn load_issue_runs(conn: &Connection, key: &str, number: i64) -> Result<RunsData, StoreError> {
    issues::get_issue(conn, key, number)?;
    Ok(RunsData {
        project: key.to_string(),
        runs: issue_runs(conn, key, number)?,
        usage: runs::issue_usage(conn, key, number)?,
    })
}

fn issue_runs(conn: &Connection, key: &str, number: i64) -> Result<Vec<Run>, StoreError> {
    runs::list_runs(
        conn,
        &RunFilter {
            issue: Some((key.to_string(), number)),
            limit: Some(ISSUE_RUNS),
            ..RunFilter::default()
        },
    )
}

pub struct RunPageData {
    pub user: User,
    pub project: Project,
    pub detail: RunDetail,
    pub last_event: i64,
    /// Why the run is held back, when a person may release it: its card is
    /// blocked, or it touches the same code as another run.
    pub hold: Option<String>,
    /// The hold includes unfinished blockers.
    pub hold_blocked: bool,
    /// The hold includes the open cycle.
    pub hold_cycle: bool,
    /// Every block the execution gates hold on starting the run now.
    pub blocks: Vec<aurora_store::why_blocked::ActiveBlock>,
    /// The title of the run's issue; empty when it can no longer be read.
    pub issue_title: String,
    /// The worker and folder of the run's working copy, when it ran on one.
    pub remote_copy: Option<aurora_store::remote_runs::RemoteCopy>,
    /// The task's change can be integrated from its Changes tab.
    pub integrates_here: bool,
    /// What the run's revision changes outside its context's paths.
    pub outside_paths: Option<aurora_store::write_limit::Outside>,
    pub teams: Teams,
    /// The program of the run's team and the model it has now; a run records
    /// only the model its context set.
    pub engine: Option<String>,
    pub team_model: Option<String>,
}

/// The project allows integration and the task has a change to integrate
/// (or one already integrated) on its Changes tab.
fn integrates_here(
    conn: &Connection,
    project_id: i64,
    key: &str,
    number: i64,
) -> Result<bool, StoreError> {
    Ok(aurora_store::integration::allowed(conn, project_id)?
        && aurora_store::changes::for_issue(conn, key, number)?.is_some_and(|c| {
            !c.revisions.is_empty() && c.state != aurora_store::changes::ChangeState::Abandoned
        }))
}

/// A run is shown under its own project only.
pub fn load_run(
    conn: &Connection,
    principal: &Principal,
    key: &str,
    id: i64,
) -> Result<RunPageData, StoreError> {
    let last_event = events::latest_event_id(conn)?;
    let detail = runs::get_run(conn, id)?;
    if detail.run.project != key {
        return Err(StoreError::Rejected(Rejection::NotFound("run".into())));
    }
    let blocks = aurora_store::why_blocked::for_run(conn, id)?.blocks;
    let held: Vec<&str> = blocks.iter().map(|b| b.block.reason.as_str()).collect();
    let hold = (!held.is_empty()).then(|| held.join("; "));
    let hold_blocked = blocks
        .iter()
        .any(|b| b.gate == aurora_store::blocker_hold::BLOCKER_HOLD_GATE);
    let hold_cycle = blocks
        .iter()
        .any(|b| b.gate == aurora_store::cycles::CYCLE_HOLD_GATE);
    let issue_title = issues::get_issue(conn, key, detail.run.issue_number)
        .map(|found| found.issue.title)
        .unwrap_or_default();
    let project = projects::get_project(conn, key)?;
    // Like the title, not worth losing the run page over: without it the
    // commands are shown.
    let integrates_here =
        integrates_here(conn, project.id, key, detail.run.issue_number).unwrap_or(false);
    let revision: Option<i64> =
        aurora_store::changes::for_issue(conn, key, detail.run.issue_number)
            .ok()
            .flatten()
            .and_then(|change| {
                change
                    .revisions
                    .iter()
                    .find(|r| r.run_id == id)
                    .map(|r| r.id)
            });
    let outside_paths = match revision {
        Some(revision) => aurora_store::write_limit::of_revision(conn, revision)?,
        None => None,
    };
    // Without the registry entry the page only says less.
    let agent = agents::get_agent(conn, principal, detail.run.agent_id).ok();
    let engine = agent.as_ref().and_then(|a| {
        let command = a.private.as_ref().map(|p| p.command.clone());
        command.or_else(|| a.tool.clone())
    });
    let team_model = agent.and_then(|a| a.private.and_then(|p| p.model));
    Ok(RunPageData {
        teams: Teams::load(conn, key)?,
        engine,
        team_model,
        outside_paths,
        integrates_here,
        user: auth::get_user(conn, principal.user_id)?,
        project,
        detail,
        last_event,
        hold,
        hold_blocked,
        hold_cycle,
        blocks,
        issue_title,
        remote_copy: aurora_store::remote_runs::remote_copy(conn, id)?,
    })
}

pub struct DashboardData {
    pub user: User,
    pub dashboard: Dashboard,
    pub plans: plans::Overview,
    /// Where a new idea can go.
    pub projects: Vec<Project>,
    /// Read before the rest, so a stream started after it misses nothing.
    pub last_event: i64,
}

/// The dashboard is for people, who see every project; an agent's key never
/// reaches the pages.
pub fn load_dashboard(conn: &Connection, user_id: i64) -> Result<DashboardData, StoreError> {
    let last_event = events::latest_event_id(conn)?;
    Ok(DashboardData {
        user: auth::get_user(conn, user_id)?,
        dashboard: dashboard::dashboard(conn, now_millis(), None)?,
        plans: plans::overview(conn, now_millis(), user_id)?,
        projects: projects::list_projects(conn)?,
        last_event,
    })
}

pub struct RunListData {
    pub user: User,
    pub filter: run_list::Filter,
    pub page: i64,
    pub listing: run_list::Listing,
    pub now: i64,
    /// Read before the rest, so a stream started after it misses nothing.
    pub last_event: i64,
}

/// For people, who see every project, as the dashboard.
pub fn load_run_list(
    conn: &Connection,
    user_id: i64,
    filter: run_list::Filter,
    page: i64,
) -> Result<RunListData, StoreError> {
    let last_event = events::latest_event_id(conn)?;
    let listing = run_list::list(conn, &filter, page, None)?;
    Ok(RunListData {
        user: auth::get_user(conn, user_id)?,
        filter,
        page,
        listing,
        now: now_millis(),
        last_event,
    })
}

pub struct InitiativesData {
    pub user: User,
    pub project: Project,
    pub initiatives: Vec<InitiativeView>,
    /// The planned initiatives that are ideas, by initiative id.
    pub ideas: HashMap<i64, aurora_store::ideas::Idea>,
    /// Whether the reader may approve, drop and delete sketches.
    pub may_approve: bool,
    pub last_event: i64,
}

pub struct InitiativeData {
    pub user: User,
    pub project: Project,
    pub detail: InitiativeDetail,
    pub columns: Vec<Column>,
    /// As on the board.
    pub limit_stops: HashMap<i64, Vec<String>>,
    /// Every initiative of the project, to name links and offer new ones.
    pub others: Vec<Initiative>,
    /// Whether the reader may approve a sketch.
    pub may_approve: bool,
    /// What the initiative holds as an idea, once it is planned as one.
    pub idea: Option<super::ideas::IdeaData>,
    /// What the dialogs that create or add issues and documents offer.
    pub issues: Vec<Issue>,
    pub types: Vec<IssueType>,
    pub labels: Vec<Label>,
    pub teams: Teams,
    /// In tree order.
    pub documents: Vec<(usize, DocumentSummary)>,
    pub last_event: i64,
}

pub struct DocumentsData {
    pub user: User,
    pub project: Project,
    /// `(depth, document)` in tree order.
    pub documents: Vec<(usize, DocumentSummary)>,
    /// Preselected parent of the new-document form.
    pub parent: Option<i64>,
    /// The document pinned as the coordinator's notes.
    pub pinned: Option<i64>,
    pub last_event: i64,
}

pub struct DocumentData {
    pub user: User,
    pub project: Project,
    pub detail: DocumentDetail,
    /// The project's documents in tree order, for the "Inside" and new-page pickers.
    pub documents: Vec<(usize, DocumentSummary)>,
    pub pinned: Option<i64>,
    /// Newest first.
    pub revisions: Vec<RevisionSummary>,
    /// What the link window offers.
    pub issues: Vec<Issue>,
    pub initiatives: Vec<Initiative>,
    pub last_event: i64,
}

pub struct HistoryData {
    pub user: User,
    pub project: Project,
    pub detail: DocumentDetail,
    /// Newest first.
    pub revisions: Vec<RevisionSummary>,
}

pub struct RevisionData {
    pub user: User,
    pub project: Project,
    pub detail: DocumentDetail,
    pub revision: Revision,
    /// The revision before it; the first one has none.
    pub before: Option<Revision>,
}

/// The project's initiatives without their progress, to name them.
pub(super) fn project_initiatives(
    conn: &Connection,
    key: &str,
) -> Result<Vec<Initiative>, StoreError> {
    Ok(
        initiatives::list_initiatives(conn, now_millis(), key, None)?
            .into_iter()
            .map(|view| view.initiative)
            .collect(),
    )
}

/// Results per page of `/search`.
pub const SEARCH_PAGE_SIZE: i64 = 20;

/// What the search page was asked for, as the address says it.
pub struct SearchRequest {
    pub q: String,
    pub project: Option<String>,
    pub kind: Option<String>,
    pub include_archived: bool,
    /// 1-based.
    pub page: i64,
}

pub enum SearchOutcome {
    /// No words were given yet.
    Idle,
    Found(SearchResults),
    Refused {
        message: String,
        status: StatusCode,
    },
}

pub struct SearchData {
    pub user: User,
    pub projects: Vec<Project>,
    pub q: String,
    pub project: Option<String>,
    pub kind: Option<Kind>,
    pub include_archived: bool,
    pub page: i64,
    pub outcome: SearchOutcome,
}

pub fn load_search(
    conn: &Connection,
    user_id: i64,
    request: SearchRequest,
) -> Result<SearchData, StoreError> {
    let SearchRequest {
        q,
        project,
        kind,
        include_archived,
        page,
    } = request;
    let kind_text = kind.filter(|k| !k.is_empty());
    // Ideas have no page to link to, so the page search leaves them out.
    let kind = kind_text
        .as_deref()
        .and_then(Kind::parse)
        .filter(|kind| *kind != Kind::Idea);
    let refused = |message: String, status| SearchOutcome::Refused { message, status };
    let outcome = if kind_text.is_some() && kind.is_none() {
        refused(
            "Look in cards, comments or documents.".to_string(),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
    } else if q.trim().is_empty() {
        SearchOutcome::Idle
    } else {
        let query = SearchQuery {
            q: q.clone(),
            project: project.clone(),
            kinds: Some(kind.map_or_else(
                || vec![Kind::Issue, Kind::Comment, Kind::Document],
                |k| vec![k],
            )),
            include_archived,
            limit: Some(SEARCH_PAGE_SIZE),
            offset: Some((page - 1) * SEARCH_PAGE_SIZE),
        };
        match search::search(conn, &query) {
            Ok(found) => SearchOutcome::Found(found),
            Err(StoreError::Rejected(Rejection::NotFound(_))) => refused(
                "There is no such project.".to_string(),
                StatusCode::NOT_FOUND,
            ),
            Err(StoreError::Rejected(Rejection::Invalid(reason))) => {
                refused(reason, StatusCode::UNPROCESSABLE_ENTITY)
            }
            Err(other) => return Err(other),
        }
    };
    Ok(SearchData {
        user: auth::get_user(conn, user_id)?,
        projects: projects::list_projects(conn)?,
        q,
        project,
        kind,
        include_archived,
        page,
        outcome,
    })
}

pub fn load_home(conn: &Connection, user_id: i64) -> Result<HomeData, StoreError> {
    Ok(HomeData {
        user: auth::get_user(conn, user_id)?,
        projects: projects::list_projects(conn)?,
        overviews: projects::project_overviews(conn)?,
    })
}

pub struct AgentData {
    pub owner: bool,
    pub agent: Agent,
    pub projects: Vec<Project>,
    /// Only the owner may list another user's keys.
    pub keys: Vec<ApiKey>,
    /// Template text is owner-only, so these stay empty for everyone else.
    pub prompt: Option<PromptData>,
    /// This agent's running count and queued runs.
    pub queue: runs::QueueView,
    /// The overall limit of runs at once; `None` on a server without a runner.
    pub max_runs: Option<i64>,
    /// The context a run gets when no rule matches; owner only.
    pub default_context: Option<String>,
    pub chat_rules: String,
}

/// What the first message templates of an agent team show.
pub struct PromptData {
    pub default_source: TemplateSource,
    pub templates: Vec<PromptTemplate>,
    /// Issue types per project key, for the override form.
    pub issue_types: Vec<(String, Vec<IssueType>)>,
    pub variables: Vec<VariableInfo>,
}

pub fn load_agent(conn: &Connection, reader: &Principal, id: i64) -> Result<AgentData, StoreError> {
    let agent = agents::get_agent(conn, reader, id)?;
    let keys = if reader.is_owner() {
        auth::list_keys(conn, reader, agent.user_id)?
    } else {
        Vec::new()
    };
    let all_projects = projects::list_projects(conn)?;
    let prompt = if reader.is_owner() {
        let mut issue_types = Vec::new();
        for project in &all_projects {
            issue_types.push((
                project.key.clone(),
                projects::list_issue_types(conn, &project.key)?,
            ));
        }
        Some(PromptData {
            default_source: prompt::agent_default_source(conn, id)?,
            templates: prompt::list_templates(conn, reader, id)?,
            issue_types,
            variables: prompt::variable_catalogue(),
        })
    } else {
        None
    };
    let default_context = if reader.is_owner() {
        aurora_store::contexts::get_rules(conn, reader, id)?.default_context
    } else {
        None
    };
    Ok(AgentData {
        default_context,
        chat_rules: aurora_store::card_chats::rules(conn, id)?,
        owner: reader.is_owner(),
        agent,
        projects: all_projects,
        keys,
        prompt,
        queue: runs::queue_view(conn, None, Some(id))?,
        max_runs: None,
    })
}

/// Every open issue of the project (the API pages at 200).
pub(super) fn all_issues(conn: &Connection, key: &str) -> Result<Vec<Issue>, StoreError> {
    let mut found = Vec::new();
    loop {
        let filter = IssueFilter {
            limit: Some(issues::MAX_LIMIT),
            offset: Some(i64::try_from(found.len()).unwrap_or(i64::MAX)),
            ..IssueFilter::default()
        };
        let page = issues::list_issues(conn, key, &filter)?;
        let got = page.issues.len();
        found.extend(page.issues);
        if got == 0 || i64::try_from(found.len()).unwrap_or(i64::MAX) >= page.total {
            return Ok(found);
        }
    }
}

pub fn load_board(conn: &Connection, user_id: i64, key: &str) -> Result<BoardData, StoreError> {
    let last_event = events::latest_event_id(conn)?;
    Ok(BoardData {
        teams: Teams::load(conn, key)?,
        user: auth::get_user(conn, user_id)?,
        project: projects::get_project(conn, key)?,
        columns: projects::list_columns(conn, key)?,
        issues: all_issues(conn, key)?,
        types: projects::list_issue_types(conn, key)?,
        labels: projects::list_labels(conn, key)?,
        users: auth::list_users(conn)?,
        initiatives: project_initiatives(conn, key)?,
        cycles: cycles::list_cycles(conn, key, None)?,
        blockers: links::open_blockers(conn, key)?,
        limit_stops: aurora_store::workflow_engine::marked_cards(conn, key)?,
        triage: aurora_store::intake::board_statuses(conn, key)?,
        removals: aurora_store::removal::open_cards(conn, key)?,
        notes: aurora_store::notes::info(conn, key)?,
        running: runs::list_runs(
            conn,
            &RunFilter {
                status: Some(RunStatus::Running),
                allowed_projects: Some(vec![key.to_string()]),
                limit: Some(200),
                ..RunFilter::default()
            },
        )?,
        now: now_millis(),
        last_event,
    })
}

pub fn load_initiatives(
    conn: &Connection,
    principal: &Principal,
    key: &str,
) -> Result<InitiativesData, StoreError> {
    let last_event = events::latest_event_id(conn)?;
    let project = projects::get_project(conn, key)?;
    Ok(InitiativesData {
        user: auth::get_user(conn, principal.user_id)?,
        may_approve: aurora_store::ideas::may_approve(conn, principal, project.id)?,
        project,
        initiatives: initiatives::list_initiatives(conn, now_millis(), key, None)?,
        ideas: aurora_store::ideas::by_initiative(conn, key)?,
        last_event,
    })
}

pub fn load_initiative(
    conn: &Connection,
    principal: &Principal,
    key: &str,
    id: i64,
) -> Result<InitiativeData, StoreError> {
    let last_event = events::latest_event_id(conn)?;
    let project = projects::get_project(conn, key)?;
    Ok(InitiativeData {
        user: auth::get_user(conn, principal.user_id)?,
        may_approve: aurora_store::ideas::may_approve(conn, principal, project.id)?,
        others: project_initiatives(conn, key)?,
        project,
        detail: initiatives::get_initiative(
            conn,
            now_millis(),
            key,
            id,
            Some(issues::MAX_LIMIT),
            None,
        )?,
        columns: projects::list_columns(conn, key)?,
        limit_stops: aurora_store::workflow_engine::marked_cards(conn, key)?,
        idea: None,
        issues: all_issues(conn, key)?,
        types: projects::list_issue_types(conn, key)?,
        labels: projects::list_labels(conn, key)?,
        teams: Teams::load(conn, key)?,
        documents: documents::in_tree_order(documents::list_documents(conn, key, false)?),
        last_event,
    })
}

/// The task's Changes tab: the task, its change and the project's repository.
pub struct ChangesData {
    pub user: User,
    pub project: Project,
    pub issue: Issue,
    pub change: Option<aurora_store::changes::Change>,
    /// The newest attempt to integrate the change.
    pub integration: Option<aurora_store::integration::Attempt>,
    /// The project allows integration.
    pub integration_allowed: bool,
    /// The reader may ask to integrate.
    pub may_integrate: bool,
    /// The branch the newest revision would be integrated into.
    pub target: Option<String>,
    /// Why that would be refused, known beforehand (filled in by the page
    /// handler, which can ask the repository).
    pub checked_out: Option<String>,
    /// Where the newest revision stands with the review gate.
    pub review_standing: aurora_store::review_gate::Standing,
    /// The reader may override that gate.
    pub may_override: bool,
    /// The newest revision's validation, and whether its gate blocks it.
    pub validation: aurora_store::validation_gate::Validation,
    pub validation_blocks: bool,
    /// What the newest revision changes outside its context's paths.
    pub outside_paths: Option<aurora_store::write_limit::Outside>,
    /// Why the reader has no Approve button, and who has one.
    pub no_approval: Option<String>,
    /// Why the last press of Integrate did nothing, shown above the button.
    pub notice: Option<String>,
    /// The reviews of the change, oldest first.
    pub reviews: Vec<aurora_store::reviews::Review>,
    /// The decisions the reader may record on the newest revision's review.
    pub may_decide: Vec<aurora_store::reviews::Verdict>,
    /// The agent the reader is offered to start on a request for changes.
    pub rework: Option<aurora_store::review_notes::Rework>,
    /// Why the last decision from the page was not recorded.
    pub review_notice: Option<String>,
    /// The threads of the newest revision's review, oldest first.
    pub threads: Vec<aurora_store::review_comments::Thread>,
    /// The reader's key may write comments.
    pub may_comment: bool,
    /// The reader may resolve or reopen any thread of that review (a
    /// thread's own author always may resolve theirs).
    pub may_resolve: bool,
    /// The line whose comment box the page was asked to open.
    pub compose: Option<aurora_store::review_comments::Anchor>,
    /// Why the last comment from the page was not saved.
    pub comment_notice: Option<String>,
    /// The open threads of earlier revisions' reviews, oldest first, each
    /// with what became of it in the newest revision (filled in by the page
    /// handler, which can make diffs).
    pub earlier: Vec<Earlier>,
    /// The older revision the reader last decided on or commented on.
    pub since_review: Option<String>,
    /// How the diff is laid out for this reader (set by the page handler).
    pub layout: super::diff_view::Layout,
}

/// An open thread of an earlier revision's review.
pub struct Earlier {
    pub thread: aurora_store::review_comments::Thread,
    /// The revision the thread was written on.
    pub revision: String,
    /// Where its line sits in the newest revision; `None` for a general
    /// thread, and until the page handler has followed it.
    pub placement: Option<crate::gitwork::carry::Placement>,
}

pub fn load_changes(
    conn: &Connection,
    principal: &Principal,
    key: &str,
    number: i64,
) -> Result<ChangesData, StoreError> {
    use aurora_store::integration;
    let project = projects::get_project(conn, key)?;
    let change = aurora_store::changes::for_issue(conn, key, number)?;
    let latest = match &change {
        Some(change) => integration::latest(conn, change.id)?,
        None => None,
    };
    let reviews = aurora_store::reviews::for_issue(conn, key, number)?;
    let newest = change
        .as_ref()
        .and_then(|c| c.revisions.last().map(|r| r.id));
    let current = reviews
        .iter()
        .find(|r| Some(r.revision_id) == newest)
        .map(|r| r.id);
    let (threads, may_resolve) = match current {
        Some(review) => (
            aurora_store::review_comments::threads(conn, key, number, review)?,
            aurora_store::review_comments::may_resolve_any(conn, principal, key, number, review)?,
        ),
        None => (Vec::new(), false),
    };
    let may_comment = principal.scope.allows_writes()
        && change
            .as_ref()
            .is_some_and(|c| current.is_some() || (c.state.is_active() && newest.is_some()));
    let mut earlier = Vec::new();
    let mut since_review = None;
    for review in reviews.iter().filter(|r| Some(r.revision_id) != newest) {
        let found = aurora_store::review_comments::threads(conn, key, number, review.id)?;
        let wrote = |c: &aurora_store::comments::Comment| c.author.id == principal.user_id;
        let took_part = review
            .decisions
            .iter()
            .any(|d| d.actor_id == principal.user_id)
            || found
                .iter()
                .any(|t| wrote(&t.comment) || t.comment.replies.iter().any(wrote));
        if took_part {
            since_review = Some(review.revision.clone());
        }
        earlier.extend(
            found
                .into_iter()
                .filter(|t| t.resolved.is_none())
                .map(|thread| Earlier {
                    thread,
                    revision: review.revision.clone(),
                    placement: None,
                }),
        );
    }
    let review_standing = match &change {
        Some(change) => aurora_store::review_gate::standing(conn, project.id, change.id)?,
        None => aurora_store::review_gate::Standing::Clear,
    };
    let project_id = project.id;
    Ok(ChangesData {
        earlier,
        since_review,
        layout: super::diff_view::Layout::default(),
        threads,
        may_comment,
        may_resolve,
        compose: None,
        comment_notice: None,
        user: auth::get_user(conn, principal.user_id)?,
        integration_allowed: integration::allowed(conn, project.id)?,
        may_integrate: principal.scope.allows_writes()
            && integration::may_integrate(conn, principal, project.id)?,
        target: match change.as_ref().and_then(|c| c.revisions.last()) {
            Some(newest) => {
                integration::target_of(conn, project.base_branch.as_deref(), newest.run_id)?
            }
            None => None,
        },
        checked_out: None,
        issue: issues::get_issue(conn, key, number)?.issue,
        project,
        reviews,
        may_decide: aurora_store::reviews::open_to(conn, principal, key, number)?,
        review_standing,
        may_override: principal.scope.allows_writes() && principal.is_owner(),
        validation: aurora_store::validation_gate::for_issue(conn, key, number)?,
        validation_blocks: match &change {
            Some(change) => aurora_store::validation_gate::blocks(conn, project_id, change.id)?,
            None => false,
        },
        outside_paths: match change.as_ref().and_then(|c| c.revisions.last()) {
            Some(newest) => aurora_store::write_limit::of_revision(conn, newest.id)?,
            None => None,
        },
        no_approval: aurora_store::reviews::why_no_approval(conn, principal, key, number)?,
        change,
        integration: latest,
        notice: None,
        review_notice: None,
        rework: aurora_store::review_notes::rework(conn, principal, key, number)?,
    })
}

/// How much of a text file the page shows; the rest is a download.
pub const TEXT_VIEW_BYTES: usize = 256 * 1024;

pub struct ArtifactsData {
    pub project: Project,
    pub issue: Issue,
    pub artifacts: Vec<aurora_store::artifacts::Artifact>,
    /// The artifact whose history is shown, with every revision.
    pub selected: Option<aurora_store::artifacts::Artifact>,
    /// The address names it; otherwise it is the first of the list.
    pub picked: bool,
    /// The revision number shown.
    pub shown: i64,
    pub actual_size: bool,
    /// The viewer asked for.
    pub view: super::artifact_images::ImageView,
    /// The revisions picked for comparison.
    pub compare: (Option<i64>, Option<i64>),
    /// Whether the shown picture is as wide as it is high.
    pub square: bool,
    pub users: Vec<User>,
    /// The start of the shown revision's text, when it is a text file.
    pub text: Option<Result<(String, bool), String>>,
    /// The decisions on the shown revision, oldest first.
    pub decisions: Vec<aurora_store::artifact_review::Decision>,
    /// The comments on the shown revision, oldest first.
    pub comments: Vec<aurora_store::comments::Comment>,
    /// Whether the reader's key may decide and comment.
    pub may_write: bool,
    /// Whether the project counts an agent's decision.
    pub agent_counts: bool,
    /// Why the last press did nothing.
    pub notice: Option<String>,
}

pub fn load_artifacts(
    conn: &Connection,
    may_write: bool,
    key: &str,
    number: i64,
    artifact: Option<i64>,
    revision: Option<i64>,
) -> Result<ArtifactsData, StoreError> {
    let artifacts = aurora_store::artifacts::list_artifacts(conn, key, number)?;
    let chosen = artifact
        .and_then(|id| artifacts.iter().find(|a| a.id == id))
        .or(artifacts.first())
        .map(|a| a.id);
    let selected = match chosen {
        Some(id) => Some(aurora_store::artifacts::get_artifact(conn, key, id)?),
        None => None,
    };
    let shown = selected
        .as_ref()
        .and_then(|a| {
            revision
                .filter(|n| a.revisions.iter().any(|r| r.number == *n))
                .or_else(|| a.latest.as_ref().map(|r| r.number))
        })
        .unwrap_or(0);
    let (decisions, comments) = match &selected {
        Some(artifact) if shown > 0 => {
            let revision = artifact.revisions.iter().find(|r| r.number == shown);
            (
                match revision {
                    Some(r) => aurora_store::artifact_review::decisions(conn, r.id)?,
                    None => Vec::new(),
                },
                aurora_store::artifact_review::list_comments(conn, key, artifact.id, shown)?,
            )
        }
        _ => (Vec::new(), Vec::new()),
    };
    let project = projects::get_project(conn, key)?;
    Ok(ArtifactsData {
        issue: issues::get_issue(conn, key, number)?.issue,
        artifacts,
        picked: artifact.is_some() && artifact == chosen,
        selected,
        shown,
        actual_size: false,
        view: Default::default(),
        compare: (None, None),
        square: false,
        users: auth::list_users(conn)?,
        text: None,
        decisions,
        comments,
        may_write,
        agent_counts: aurora_store::reviews::agent_approvals_count(conn, project.id)?,
        notice: None,
        project,
    })
}

pub fn load_issue(
    conn: &Connection,
    user_id: i64,
    key: &str,
    number: i64,
) -> Result<IssueData, StoreError> {
    let last_event = events::latest_event_id(conn)?;
    let detail = issues::get_issue(conn, key, number)?;
    let parent_title = match detail.issue.parent {
        Some(parent) => Some(issues::get_issue(conn, key, parent)?.issue.title),
        None => None,
    };
    let activity = events::issue_activity(conn, detail.issue.id, ACTIVITY_LIMIT)?;
    let areas = aurora_store::areas::check_issue(conn, key, number)?;
    let areas_copy = match areas.run_id {
        Some(run_id) => aurora_store::remote_runs::remote_copy(conn, run_id)?,
        None => None,
    };
    let project_id = projects::get_project(conn, key)?.id;
    let integrates_here = integrates_here(conn, project_id, key, number)?;
    let earlier_cycles = cycles::closed_cycles_of(conn, detail.issue.id)?;
    Ok(IssueData {
        integrates_here,
        cycles: cycles::list_cycles(conn, key, None)?,
        earlier_cycles,
        teams: Teams::load(conn, key)?,
        brief: None,
        contexts: aurora_store::project_contexts::list(conn, key)?,
        user: auth::get_user(conn, user_id)?,
        project: projects::get_project(conn, key)?,
        detail,
        parent_title,
        columns: projects::list_columns(conn, key)?,
        types: projects::list_issue_types(conn, key)?,
        labels: projects::list_labels(conn, key)?,
        users: auth::list_users(conn)?,
        initiatives: project_initiatives(conn, key)?,
        activity,
        comments: comments::list_comments(conn, key, number)?,
        questions: questions::on_card(conn, now_millis(), key, number)?,
        runs: issue_runs(conn, key, number)?,
        usage: runs::issue_usage(conn, key, number)?,
        areas,
        areas_copy,
        created_by_workflow: aurora_store::workflow_engine::created_by(conn, key, number)?,
        waiting_links: aurora_store::workflow_engine::waiting(conn, key, number)?,
        limit_markers: aurora_store::workflow_engine::limit_markers(conn, key, number)?,
        blocks: aurora_store::why_blocked::for_issue(conn, key, number)?.blocks,
        upcoming: aurora_store::workflow_engine::upcoming(conn, key, number)?,
        validation: aurora_store::validation_gate::for_issue(conn, key, number)?,
        link_answer: None,
        revisions: aurora_store::changes::for_issue(conn, key, number)?
            .map_or(0, |change| change.revisions.len()),
        last_event,
        artifact_count: aurora_store::artifacts::count_artifacts(conn, key, number)?,
    })
}

pub fn load_documents(
    conn: &Connection,
    user_id: i64,
    key: &str,
    parent: Option<i64>,
) -> Result<DocumentsData, StoreError> {
    let last_event = events::latest_event_id(conn)?;
    Ok(DocumentsData {
        user: auth::get_user(conn, user_id)?,
        project: projects::get_project(conn, key)?,
        documents: documents::in_tree_order(documents::list_documents(conn, key, false)?),
        parent,
        pinned: aurora_store::notes::info(conn, key)?
            .pinned
            .map(|notes| notes.document_id),
        last_event,
    })
}

pub fn load_document(
    conn: &Connection,
    user_id: i64,
    key: &str,
    id: i64,
) -> Result<DocumentData, StoreError> {
    let last_event = events::latest_event_id(conn)?;
    let issue_filter = IssueFilter {
        limit: Some(issues::MAX_LIMIT),
        ..IssueFilter::default()
    };
    Ok(DocumentData {
        user: auth::get_user(conn, user_id)?,
        project: projects::get_project(conn, key)?,
        detail: documents::get_document(conn, key, id)?,
        documents: documents::in_tree_order(documents::list_documents(conn, key, false)?),
        pinned: aurora_store::notes::info(conn, key)?
            .pinned
            .map(|notes| notes.document_id),
        revisions: documents::list_revisions(conn, key, id)?,
        issues: issues::list_issues(conn, key, &issue_filter)?.issues,
        initiatives: project_initiatives(conn, key)?,
        last_event,
    })
}

pub fn load_history(
    conn: &Connection,
    user_id: i64,
    key: &str,
    id: i64,
) -> Result<HistoryData, StoreError> {
    Ok(HistoryData {
        user: auth::get_user(conn, user_id)?,
        project: projects::get_project(conn, key)?,
        detail: documents::get_document(conn, key, id)?,
        revisions: documents::list_revisions(conn, key, id)?,
    })
}

pub fn load_revision(
    conn: &Connection,
    user_id: i64,
    key: &str,
    id: i64,
    number: i64,
) -> Result<RevisionData, StoreError> {
    Ok(RevisionData {
        user: auth::get_user(conn, user_id)?,
        project: projects::get_project(conn, key)?,
        detail: documents::get_document(conn, key, id)?,
        revision: documents::get_revision(conn, key, id, number)?,
        before: if number > 1 {
            Some(documents::get_revision(conn, key, id, number - 1)?)
        } else {
            None
        },
    })
}

/// The comments list alone, for the live refresh of an issue page.
pub struct CommentsData {
    pub viewer: User,
    pub comments: Vec<Comment>,
    pub teams: Teams,
    pub questions: CardQuestions,
}

pub fn load_comments(
    conn: &Connection,
    user_id: i64,
    key: &str,
    number: i64,
) -> Result<CommentsData, StoreError> {
    Ok(CommentsData {
        viewer: auth::get_user(conn, user_id)?,
        comments: comments::list_comments(conn, key, number)?,
        teams: Teams::load(conn, key)?,
        questions: questions::on_card(conn, now_millis(), key, number)?,
    })
}

/// The activity list alone, for the live refresh of an issue page.
pub struct ActivityData {
    pub columns: Vec<Column>,
    pub types: Vec<IssueType>,
    pub labels: Vec<Label>,
    pub users: Vec<User>,
    pub initiatives: Vec<Initiative>,
    pub cycles: Vec<Cycle>,
    pub activity: Vec<Event>,
    pub teams: Teams,
    /// Who holds the card.
    pub assignee: Option<i64>,
}

pub fn load_activity(
    conn: &Connection,
    key: &str,
    number: i64,
) -> Result<ActivityData, StoreError> {
    let detail = issues::get_issue(conn, key, number)?;
    Ok(ActivityData {
        columns: projects::list_columns(conn, key)?,
        types: projects::list_issue_types(conn, key)?,
        labels: projects::list_labels(conn, key)?,
        users: auth::list_users(conn)?,
        initiatives: project_initiatives(conn, key)?,
        cycles: cycles::list_cycles(conn, key, None)?,
        activity: events::issue_activity(conn, detail.issue.id, ACTIVITY_LIMIT)?,
        teams: Teams::load(conn, key)?,
        assignee: detail.issue.assignee_id,
    })
}
