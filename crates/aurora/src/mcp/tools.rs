//! The tools of the MCP endpoint: definitions (name, description, JSON Schema,
//! annotations) and their implementations.
//!
//! Every tool calls the same store functions as the REST handlers, with the
//! key's [`Principal`] as the actor, in one transaction (`Store::write`) or one
//! read (`Store::read`). Name-or-id conveniences (a column by name or state
//! type, a label or a user by name) are resolved inside that transaction, so
//! a call is atomic and the lookup cannot go stale.
//!
//! A tool that fails returns a result with `isError: true` and a sentence that
//! says what to fix (the protocol-level errors are the transport's business).

use std::sync::OnceLock;

use aurora_store::agents;
use aurora_store::auth::{self, Principal, Role};
use aurora_store::automations::{self, NewRule, RulePatch};
use aurora_store::card_chats::planning;
use aurora_store::comments::{self, NewComment};
use aurora_store::contexts::{self, ContextPatch, NewContext};
use aurora_store::cycle_check;
use aurora_store::cycles::{self, CycleState};
use aurora_store::documents::{self, DocumentPatch, NewDocument};
use aurora_store::failpoints::{self, Point};
use aurora_store::idea_evaluation::{self, EvaluationStatus};
use aurora_store::ideas;
use aurora_store::initiative_content;
use aurora_store::initiatives::{self, InitiativeStatus};
use aurora_store::intake::{self, MarkPatch};
use aurora_store::issues::{self, IssueFilter, IssuePatch, MoveTarget, NewIssue, ParentFilter};
use aurora_store::links::{self, LinkKind};
use aurora_store::outcome::RunOutcome;
use aurora_store::projects::{self, StateType};
use aurora_store::request_log::{self, Reply, RequestKey, Run};
use aurora_store::runs;
use aurora_store::rusqlite::{Connection, Transaction};
use aurora_store::search::{self, Kind, SearchQuery, Segment};
use aurora_store::teams::Named as TeamNamed;
use aurora_store::webhooks::{self, NewWebhook, UrlPolicy, WebhookPatch};
use aurora_store::workflow_templates::{self, ExportOptions, Import};
use aurora_store::workflows::rule_view;
use aurora_store::workflows::{self, Draft, Edit, PauseRequest};
use aurora_store::{Rejection, Store, StoreError, now_millis, workflow_engine};
use aurora_store::{artifact_review, artifacts, test_definitions, validation_policy};
use aurora_store::{
    idea_delivery, idea_discovery, idea_planner, idea_planning, idea_replanning, workflow_limits,
};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::auth::Access;
use crate::completion::{self, Checks};
use crate::routes::LinkTarget;
use crate::teams;

mod attach;
pub(crate) use attach::with_run;

/// What a successful tool returns: a short sentence and the data.
struct Done {
    summary: String,
    data: Value,
    /// The answer of an earlier call with the same `request_id`.
    replayed: bool,
}

type Outcome = Result<Done, String>;

const DEFAULT_ISSUE_PAGE: i64 = 25;
const MAX_ISSUE_PAGE: i64 = 100;
const DEFAULT_COMMENT_PAGE: usize = 30;
const MAX_COMMENT_PAGE: usize = 100;
const DEFAULT_DOCUMENT_PAGE: usize = 100;
const MAX_DOCUMENT_PAGE: usize = 500;
const DEFAULT_SEARCH_PAGE: i64 = 10;
const MAX_SEARCH_PAGE: i64 = 50;
const LIST_DESCRIPTION_CHARS: usize = 300;
const LIST_COMMENT_CHARS: usize = 2_000;
const DEFAULT_BODY_CHARS: usize = 50_000;

// ---- definitions ----

pub struct Spec {
    pub name: &'static str,
    description: &'static str,
    pub read_only: bool,
    destructive: bool,
    idempotent: bool,
    schema: Value,
}

impl Spec {
    fn definition(&self) -> Value {
        let title = self
            .name
            .split('_')
            .enumerate()
            .map(|(i, word)| {
                if i == 0 {
                    let mut chars = word.chars();
                    chars
                        .next()
                        .map(|c| c.to_uppercase().chain(chars).collect::<String>())
                        .unwrap_or_default()
                } else {
                    word.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        json!({
            "name": self.name,
            "title": title,
            "description": self.description,
            "inputSchema": self.schema,
            "annotations": {
                "title": title,
                "readOnlyHint": self.read_only,
                "destructiveHint": self.destructive,
                "idempotentHint": self.idempotent,
                "openWorldHint": false,
            },
        })
    }
}

fn string(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}

fn integer(description: &str) -> Value {
    json!({ "type": "integer", "description": description })
}

fn team_schema() -> Value {
    json!({"type": ["integer", "string"], "description": "Team user id or name"})
}

fn nullable_integer(description: &str) -> Value {
    json!({ "type": ["integer", "null"], "description": description })
}

fn boolean(description: &str) -> Value {
    json!({ "type": "boolean", "description": description })
}

fn object(properties: Vec<(&str, Value)>, required: &[&str]) -> Value {
    let properties: Map<String, Value> = properties
        .into_iter()
        .map(|(name, schema)| (name.to_string(), schema))
        .collect();
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

const ISSUE_HELP: &str = "KEY-n, e.g. TRK-12 (alternative to project + number)";

fn issue_props() -> Vec<(&'static str, Value)> {
    vec![
        ("issue", string(ISSUE_HELP)),
        (
            "project",
            string("Project key; only with number, instead of issue"),
        ),
        ("number", integer("Issue number; only with project")),
    ]
}

fn with(
    mut base: Vec<(&'static str, Value)>,
    more: Vec<(&'static str, Value)>,
) -> Vec<(&'static str, Value)> {
    base.extend(more);
    base
}

/// The schema of a tool that acts on one idea.
fn idea_schema(more: Vec<(&str, Value)>, required: &[&str]) -> Value {
    let mut properties = vec![
        ("project", string("Project key, e.g. TRK")),
        ("number", integer("Idea number")),
    ];
    properties.extend(more);
    let mut all = vec!["project", "number"];
    all.extend_from_slice(required);
    object(properties, &all)
}

/// The schema of a planning tool: the idea, named by its number or by the
/// initiative it is.
fn planning_schema(more: Vec<(&str, Value)>, required: &[&str]) -> Value {
    let mut properties = vec![
        ("project", string("Project key, e.g. TRK")),
        ("initiative", integer("Initiative id; or give `number`")),
        (
            "number",
            integer("Idea number, instead of the initiative id"),
        ),
    ];
    properties.extend(more);
    let mut all = vec!["project"];
    all.extend_from_slice(required);
    object(properties, &all)
}

/// The number a planning tool means.
async fn planned_number(store: &Store, args: &mut Args, key: &str) -> Result<i64, String> {
    if !args.map.contains_key("initiative") {
        return args.req_i64("number");
    }
    let id = args.req_i64("initiative")?;
    if args.map.contains_key("number") {
        return Err("give `initiative` or `number`, not both".to_string());
    }
    let key = key.to_string();
    store
        .read(move |c| idea_planner::number_of(c, &key, id))
        .await
        .map_err(describe)
}

/// The schema of a tool that acts on one initiative.
fn initiative_schema(more: Vec<(&str, Value)>, required: &[&str]) -> Value {
    let mut properties = vec![
        ("project", string("Project key, e.g. TRK")),
        ("id", integer("Initiative id")),
    ];
    properties.extend(more);
    let mut all = vec!["project", "id"];
    all.extend_from_slice(required);
    object(properties, &all)
}

fn initiative_props() -> Vec<(&'static str, Value)> {
    vec![
        ("description", string("The text: what it is for")),
        (
            "status",
            json!({"type": "string", "enum": ["proposed", "planned", "active", "paused", "completed", "canceled"]}),
        ),
        ("target_date", string("YYYY-MM-DD")),
    ]
}

fn requirement_props() -> Vec<(&'static str, Value)> {
    vec![
        ("text", string("The requirement")),
        (
            "kind",
            json!({"type": "string", "enum": ["must", "should", "question"]}),
        ),
        (
            "status",
            json!({"type": "string", "enum": ["open", "answered", "covered"]}),
        ),
    ]
}

fn column_props() -> Vec<(&'static str, Value)> {
    vec![
        ("column_id", integer("Column id (from get_project)")),
        ("column", string("Column name (case-insensitive)")),
        (
            "state_type",
            json!({
                "type": "string",
                "enum": ["idea", "proposal", "backlog", "unstarted", "started", "completed", "canceled"],
                "description": "The first column of this state type, in board order",
            }),
        ),
    ]
}

fn priority_schema(nullable: bool) -> Value {
    if nullable {
        json!({
            "type": ["string", "null"],
            "enum": ["urgent", "high", "medium", "low", null],
            "description": "Priority; null clears it",
        })
    } else {
        json!({
            "type": "string",
            "enum": ["urgent", "high", "medium", "low"],
            "description": "Priority",
        })
    }
}

fn labels_schema(what: &str) -> Value {
    json!({
        "type": "array",
        "items": { "type": ["integer", "string"] },
        "description": what,
    })
}

fn link_to_schema() -> Value {
    json!({
        "type": ["integer", "string"],
        "description": "The other issue: a number in the same project or KEY-n",
    })
}

fn definition() -> (&'static str, Value) {
    (
        "definition",
        json!({"type": "object", "description": "The workflow: {name, description?, round_limit?, budget, caps?, hold_label?, burst? {changes, window_seconds}, plan_document?, plan_label?, nodes (one may have validator: true), links}"}),
    )
}

fn read_spec(name: &'static str, description: &'static str, schema: Value) -> Spec {
    Spec {
        name,
        description,
        read_only: true,
        destructive: false,
        idempotent: true,
        schema,
    }
}

const REQUEST_ID_HELP: &str = "Optional request id, 8 to 128 characters of A-Z a-z 0-9 . _ : -. Repeating a call with the same id and the same arguments returns the first result and changes nothing; the same id with other arguments is an error. Use it to retry safely after a timeout.";

/// Every tool that changes data also accepts `request_id`.
fn write_spec(
    name: &'static str,
    description: &'static str,
    mut schema: Value,
    destructive: bool,
    idempotent: bool,
) -> Spec {
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        properties.insert("request_id".into(), string(REQUEST_ID_HELP));
    }
    Spec {
        name,
        description,
        read_only: false,
        destructive,
        idempotent,
        schema,
    }
}

fn build_specs() -> Vec<Spec> {
    let project = || ("project", string("Project key, e.g. TRK"));
    vec![
        read_spec(
            "list_projects",
            "List the projects with their key and name.",
            object(vec![], &[]),
        ),
        read_spec(
            "get_project",
            "Describe one project: its columns with state types (use state types, not names, to decide what a column means), issue types, labels and initiatives with progress. Call this before creating or moving issues to learn the ids.",
            object(vec![project()], &["project"]),
        ),
        read_spec(
            "list_issues",
            "List the issues of a project, ordered by column and position, with filters. Descriptions are shortened; use get_issue for the full text. Results are paged: pass next_offset as offset to continue.",
            object(
                with(
                    vec![project()],
                    vec![
                        ("column_id", integer("Only issues in this column id")),
                        ("column", string("Only issues in the column with this name")),
                        (
                            "state_type",
                            json!({
                                "type": "string",
                                "enum": ["idea", "proposal", "backlog", "unstarted", "started", "completed", "canceled"],
                                "description": "Only issues in columns of this state type",
                            }),
                        ),
                        ("label_id", integer("Only issues with this label id")),
                        ("label", string("Only issues with the label of this name")),
                        (
                            "context_id",
                            integer("Only issues with this project context id"),
                        ),
                        (
                            "assignee_id",
                            integer("Only issues assigned to this user id"),
                        ),
                        (
                            "parent",
                            json!({
                                "type": ["integer", "string"],
                                "description": "Only children of this issue number, or the text none for top-level issues",
                            }),
                        ),
                        (
                            "include_archived",
                            boolean("Include archived issues (default false)"),
                        ),
                        ("archived_only", boolean("Only archived issues")),
                        ("limit", integer("Page size, default 25, at most 100")),
                        ("offset", integer("Issues to skip, default 0")),
                    ],
                ),
                &["project"],
            ),
        ),
        read_spec(
            "get_issue",
            "Read one issue completely: fields, column, labels, children, links (blocks, blocked_by, related), linked documents, the number of comments and `validation` (state not_required, pending, passed, failed or inconclusive for the newest revision, apart from the column; the revision, each required check and the failed ones). Use list_comments for the comments.",
            object(issue_props(), &[]),
        ),
        write_spec(
            "create_issue",
            "Create an issue. type is needed unless the project has exactly one issue type; the column defaults to the first backlog column.",
            object(
                with(
                    with(
                        vec![
                            project(),
                            ("title", string("Title, at most 300 characters")),
                            (
                                "description",
                                string("Description (Markdown), at most 50000 characters"),
                            ),
                            ("type_id", integer("Issue type id (from get_project)")),
                            ("type", string("Issue type name, instead of type_id")),
                        ],
                        column_props(),
                    ),
                    vec![
                        (
                            "assignee_id",
                            integer(
                                "Team (or agent user) id to assign; a person's id means their own team",
                            ),
                        ),
                        ("context_id", integer("Context id in this project")),
                        (
                            "assignee",
                            string("Team or user name to assign, instead of assignee_id"),
                        ),
                        ("parent", link_to_schema()),
                        ("initiative", integer("Initiative id of the same project")),
                        ("priority", priority_schema(false)),
                        ("labels", labels_schema("Label ids or names")),
                    ],
                ),
                &["project", "title"],
            ),
            false,
            false,
        ),
        write_spec(
            "create_follow_up",
            "Ask another team (or context) for work your task needs: makes a task for it which blocks your task. Give team, context_id or both. An agent also gives description and done_when; its task waits for a person and starts nothing. Asking again the same with the same title returns the open one.",
            object(
                with(
                    issue_props(),
                    vec![
                        (
                            "team",
                            json!({"type": ["integer", "string"], "description": "The team that is to do the work, by user id or name (see list_teams)"}),
                        ),
                        (
                            "context_id",
                            integer(
                                "The context that is to do the work; with team, which of its areas",
                            ),
                        ),
                        ("title", string("Title, at most 300 characters")),
                        ("description", string("What is needed and why (Markdown)")),
                        ("done_when", string("How to tell it is done")),
                        (
                            "type_id",
                            integer("Issue type id; your task's type if left out"),
                        ),
                        ("priority", priority_schema(false)),
                    ],
                ),
                &["title"],
            ),
            false,
            false,
        ),
        write_spec(
            "update_issue",
            "Change fields of an issue; only the arguments you pass change, and null clears description, assignee_id, assignee, parent, initiative and priority. labels replaces the whole label set. To change the column use move_issue.",
            object(
                with(
                    issue_props(),
                    vec![
                        ("title", string("New title")),
                        (
                            "description",
                            json!({"type": ["string", "null"], "description": "New description; null clears it"}),
                        ),
                        ("type_id", integer("Issue type id")),
                        ("type", string("Issue type name, instead of type_id")),
                        (
                            "assignee_id",
                            nullable_integer(
                                "Team (or agent user) id; a person's id means their own team; null unassigns",
                            ),
                        ),
                        (
                            "context_id",
                            nullable_integer("Project context id; null clears it"),
                        ),
                        (
                            "assignee",
                            json!({"type": ["string", "null"], "description": "Team or user name, instead of assignee_id; null unassigns"}),
                        ),
                        (
                            "parent",
                            json!({"type": ["integer", "string", "null"], "description": "Parent issue number or KEY-n of the same project; null makes it top-level"}),
                        ),
                        (
                            "initiative",
                            nullable_integer("Initiative id; null clears it"),
                        ),
                        ("priority", priority_schema(true)),
                        (
                            "labels",
                            labels_schema("The full new set of label ids or names"),
                        ),
                        (
                            "links_reviewed",
                            json!({"type": "boolean", "description": "Readiness mark: true says the card's blockers and links as they are now were reviewed"}),
                        ),
                        (
                            "standalone_reason",
                            json!({"type": ["string", "null"], "description": "Readiness mark: why the card needs no blocking or related link; null clears it"}),
                        ),
                        (
                            "open_question",
                            json!({"type": ["string", "null"], "description": "Readiness mark: a question that must be answered first; null clears it"}),
                        ),
                        (
                            "triaging",
                            json!({"type": "boolean", "description": "Readiness mark: true says triage of this card in the wanted column is under way"}),
                        ),
                    ],
                ),
                &[],
            ),
            false,
            true,
        ),
        write_spec(
            "move_issue",
            "Move an issue to a column, naming it by column_id, column (name) or state_type (the first column of that state type, e.g. completed). before or after (issue numbers in the target column) place it; without them it goes to the end. If the issue needs a person to confirm it, a move to completed is refused and the issue becomes ready for confirmation: pass note, saying exactly what the person should look at.",
            object(
                with(
                    with(issue_props(), column_props()),
                    vec![
                        ("before", link_to_schema()),
                        ("after", link_to_schema()),
                        (
                            "note",
                            string("What a person should look at, up to 4000 characters"),
                        ),
                        (
                            "skip_reason",
                            string(
                                "People only: why the card goes past the intake gate; it is recorded",
                            ),
                        ),
                    ],
                ),
                &[],
            ),
            false,
            true,
        ),
        write_spec(
            "triage_issue",
            "Decide about a card in the wanted column (people and the project's triage agent). outcome: ready (refine title, description, type_id, labels, areas, blocked_by, related, standalone_reason; the card moves into the working list if it passes the gate), needs_info (questions), split (cards), duplicate (duplicate_of), backlog or reject. reason is recorded as a comment. A refused call changes nothing.",
            object(
                with(
                    issue_props(),
                    vec![
                        (
                            "outcome",
                            json!({"type": "string", "enum": ["ready", "needs_info", "split", "duplicate", "backlog", "reject"]}),
                        ),
                        ("reason", string("Why, for the people of the project")),
                        ("title", string("ready: the refined title")),
                        (
                            "description",
                            string("ready: the refined text, with Goal: and Done when:"),
                        ),
                        (
                            "type_id",
                            json!({"type": "integer", "description": "ready: the issue type"}),
                        ),
                        (
                            "labels",
                            json!({"type": "array", "items": {"type": "integer"}, "description": "ready: all label ids, the size label included"}),
                        ),
                        (
                            "areas",
                            json!({"type": "array", "items": {"type": "string"}, "description": "ready: all areas of the code the card touches"}),
                        ),
                        (
                            "blocked_by",
                            json!({"type": "array", "items": {"type": "integer"}, "description": "ready: numbers of cards that block this one"}),
                        ),
                        (
                            "related",
                            json!({"type": "array", "items": {"type": "integer"}, "description": "ready: numbers of related cards"}),
                        ),
                        (
                            "standalone_reason",
                            string("ready: why the card needs no link"),
                        ),
                        (
                            "questions",
                            json!({"type": "array", "items": {"type": "string"}, "description": "needs_info: what the author must answer"}),
                        ),
                        (
                            "duplicate_of",
                            json!({"type": "integer", "description": "duplicate: number of the card this one repeats"}),
                        ),
                        (
                            "cards",
                            json!({"type": "array", "items": {"type": "object"}, "description": "split: 2 to 10 of {title, description, type_id?, labels?, ready?}"}),
                        ),
                    ],
                ),
                &["outcome", "reason"],
            ),
            false,
            true,
        ),
        write_spec(
            "review_removal",
            "Attach the options of a card's open removal request and recommend one (people, and the agent of a workflow node that reviews this card's removal). Each option is {kind: cancel_reconnect | cancel_cascade (with: card numbers) | merge (into: card number) | park | keep (reason)}; the removing ones may set runs: wait or stop. An option that does not hold for the card refuses the call. The review leaves a comment on the card. If the request cannot be assessed, pass cannot_assess with the reason and nothing else. Nothing is carried out: a person chooses.",
            object(
                with(
                    issue_props(),
                    vec![
                        (
                            "options",
                            json!({"type": "array", "items": {"type": "object"}, "description": "The options to offer; they replace any attached before"}),
                        ),
                        (
                            "recommended",
                            json!({"type": "integer", "description": "The place of the recommended option in options, counted from 1"}),
                        ),
                        ("why", string("Why that option, for the person who decides")),
                        (
                            "cannot_assess",
                            string(
                                "Instead of the three above: why the request cannot be assessed",
                            ),
                        ),
                    ],
                ),
                &[],
            ),
            false,
            true,
        ),
        write_spec(
            "archive_issue",
            "Archive an issue (soft delete: it keeps its number and can be restored with unarchive_issue). A project that reviews removals records a removal request instead.",
            object(issue_props(), &[]),
            false,
            true,
        ),
        write_spec(
            "unarchive_issue",
            "Restore an archived issue.",
            object(issue_props(), &[]),
            false,
            true,
        ),
        write_spec(
            "add_comment",
            "Comment on an issue. @name mentions a user (an agent user is notified). parent replies to a top-level comment.",
            object(
                with(
                    issue_props(),
                    vec![
                        ("body", string("Plain text, 1 to 20000 characters")),
                        (
                            "parent",
                            integer(
                                "Comment id of a live top-level comment of the issue, to reply",
                            ),
                        ),
                    ],
                ),
                &["body"],
            ),
            false,
            false,
        ),
        read_spec(
            "list_comments",
            "List the comments of an issue, oldest first, each with its replies. Long bodies are shortened.",
            object(
                with(
                    issue_props(),
                    vec![
                        (
                            "limit",
                            integer("Top-level comments per page, default 30, at most 100"),
                        ),
                        ("offset", integer("Top-level comments to skip")),
                    ],
                ),
                &[],
            ),
        ),
        read_spec(
            "list_artifacts",
            "List the artifacts of an issue (screenshots, icons, reports, builds), each with its newest revision. Revisions are never replaced; `get_artifact` lists them all.",
            object(issue_props(), &[]),
        ),
        read_spec(
            "get_artifact",
            "Read one artifact with every revision's metadata: number, storage (file or external), SHA-256, size, media type, the run and source revision it came from, who added it and when. The file itself is downloaded from `download` (a path under /api/v1).",
            object(
                vec![
                    ("project", string("Project key (or pass issue)")),
                    ("issue", string(ISSUE_HELP)),
                    ("artifact_id", integer("Artifact id from list_artifacts")),
                ],
                &["artifact_id"],
            ),
        ),
        read_spec(
            "get_artifact_review",
            "Read the review state of one artifact revision (pending, approved or rejected) and every decision made on it: who, whether a person or an agent, approve or reject, the reason, and whether it counted. Reading only: deciding is a person's action in the UI or over REST.",
            object(
                vec![
                    ("project", string("Project key (or pass issue)")),
                    ("issue", string(ISSUE_HELP)),
                    ("artifact_id", integer("Artifact id from list_artifacts")),
                    ("revision", integer("Revision number")),
                ],
                &["artifact_id", "revision"],
            ),
        ),
        read_spec(
            "list_test_definitions",
            "List the test definitions of a project by name: the command and its arguments, working folder in the repository, environment, timeout, cost class, areas covered and evidence rule. Reading only: the owner changes them.",
            object(vec![project()], &["project"]),
        ),
        read_spec(
            "get_test_definition",
            "Read one test definition of a project by its name. Reading only: the owner changes them.",
            object(
                vec![project(), ("name", string("Name of the definition"))],
                &["project", "name"],
            ),
        ),
        read_spec(
            "get_validation_policy",
            "Which checks a task needs and when: for each trigger (revision, task_completion, initiative_completion, manual) the test definitions to run, those postponed to a later trigger, and the scope (project, area or task) and workflow each comes from. Also what is required of this task alone. Do not run postponed checks early. Reading only: it follows from the project's workflows, which only the owner can change for tests.",
            object(issue_props(), &[]),
        ),
        write_spec(
            "attach_artifact",
            attach::DESCRIPTION,
            object(
                vec![
                    (
                        "name",
                        string(
                            "The artifact's name on the task, 1-200 characters; the same name adds a revision",
                        ),
                    ),
                    (
                        "media_type",
                        string(
                            "Media type of the file, e.g. image/png, text/markdown, application/zip; application/octet-stream for anything else",
                        ),
                    ),
                    (
                        "path",
                        string("A file inside your working copy (relative to it, or absolute)"),
                    ),
                    (
                        "content_base64",
                        string("The file's content, base64, instead of path"),
                    ),
                    (
                        "kind",
                        string(
                            "image, text, report, build or file; chosen from the media type when absent. Ignored for a new revision",
                        ),
                    ),
                    (
                        "note",
                        string("A short note on this revision, up to 1000 characters"),
                    ),
                ],
                &["name", "media_type"],
            ),
            false,
            false,
        ),
        write_spec(
            "edit_comment",
            "Replace the body of a comment. Only its author or the owner may.",
            object(
                vec![
                    ("project", string("Project key (or pass issue)")),
                    ("issue", string(ISSUE_HELP)),
                    ("comment_id", integer("Comment id")),
                    ("body", string("New plain text body")),
                ],
                &["comment_id", "body"],
            ),
            false,
            true,
        ),
        write_spec(
            "delete_comment",
            "Delete a comment (its replies stay). Only its author or the owner may.",
            object(
                vec![
                    ("project", string("Project key (or pass issue)")),
                    ("issue", string(ISSUE_HELP)),
                    ("comment_id", integer("Comment id")),
                ],
                &["comment_id"],
            ),
            true,
            true,
        ),
        write_spec(
            "link_issues",
            "Link two issues of one project. kind blocks: issue blocks to; blocked_by: to blocks issue; relates: symmetric; duplicates: issue is a duplicate of to. A link that would close a blocking cycle is refused.",
            object(
                with(
                    issue_props(),
                    vec![
                        ("to", link_to_schema()),
                        (
                            "kind",
                            json!({"type": "string", "enum": ["blocks", "blocked_by", "relates", "duplicates"], "description": "How issue relates to to"}),
                        ),
                    ],
                ),
                &["to", "kind"],
            ),
            false,
            false,
        ),
        read_spec(
            "get_issue_areas",
            "The areas (folders, files or named areas such as @store) an issue says it touches, and whether the files its latest run changed stayed inside them.",
            object(issue_props(), &[]),
        ),
        read_spec(
            "get_change",
            "The issue's change: its work as version control holds it (provider, identifier such as the branch, state open, published, integrated or abandoned) with its revisions oldest first (revision id, the run that made it, when, files changed). The one being worked on, else the newest; null when the issue has none. Also `integration`, the newest attempt to integrate it (state integrated with the resulting revision in result, conflict with the files involved, failed with a message; null when none), and `integration_allowed`, the project's setting.",
            object(issue_props(), &[]),
        ),
        write_spec(
            "integrate_change",
            "Integrate the issue's change into the project's base branch on the server: the newest revision is joined to the branch (forward, or a merge commit), or nothing changes and the conflicting files are reported. For a person or a coordinator agent of the project only, and only when the project allows integration; a gate that blocks it is an error with its reason, and nothing changes. request_id is required: the same call again returns the first answer and never merges twice; after a failure the same request_id tries again.",
            object(issue_props(), &["request_id"]),
            false,
            true,
        ),
        read_spec(
            "list_reviews",
            "The reviews of the issue's change, oldest first. A review belongs to one revision; a new revision starts a new review with no decisions (approvals never carry over). Each review has its state (open, approved, changes_requested, rejected), whether it is current (the newest revision of a change still worked on: the only one that takes decisions), the reviewers (person or agent), the decisions (approve, request_changes, reject, with the actor and whether the actor is a person or an agent) and person_approvals and agent_approvals counted apart. Only a person's approval makes a review approved.",
            object(issue_props(), &[]),
        ),
        read_spec(
            "get_review",
            "One review of the issue's change, as list_reviews describes it.",
            object(
                with(issue_props(), vec![("review", integer("Review id"))]),
                &["review"],
            ),
        ),
        write_spec(
            "open_review",
            "Open the review of the newest revision of the issue's change; a revision that has one already answers it and changes nothing. The reviewers of the change's previous review are asked again. revision, when given, must be the newest revision id.",
            object(
                with(
                    issue_props(),
                    vec![(
                        "revision",
                        string("Revision id from get_change; the newest when left out"),
                    )],
                ),
                &[],
            ),
            false,
            true,
        ),
        write_spec(
            "request_reviewer",
            "Ask a person or an agent (by user id) to review the current review of the issue's change. Asking the same one again changes nothing. Later revisions' reviews ask the same reviewers.",
            object(
                with(
                    issue_props(),
                    vec![
                        ("review", integer("Review id")),
                        ("user_id", integer("User id of the person or agent")),
                    ],
                ),
                &["review", "user_id"],
            ),
            false,
            true,
        ),
        write_spec(
            "decide_review",
            "Record your decision on the current review of the issue's change: approve or request_changes (a requested reviewer or the owner), or reject (the owner or a person member with write access; final). Nobody approves a revision whose run they made, and only the owner one whose run they started. Your decision is stored with your own kind (person or agent); an agent's approval never makes a review approved. Pass request_id so that a retry records one decision.",
            object(
                with(
                    issue_props(),
                    vec![
                        ("review", integer("Review id")),
                        (
                            "decision",
                            json!({"type": "string", "enum": ["approve", "request_changes", "reject"], "description": "The decision"}),
                        ),
                        ("note", string("Optional note, at most 2000 characters")),
                    ],
                ),
                &["review", "decision"],
            ),
            false,
            false,
        ),
        read_spec(
            "list_review_comments",
            "The comment threads of a review of the issue's change, oldest first, and how many are open. A thread is general (anchor null) or on a line of the reviewed revision's diff (anchor {path, side: old for a removed line or new for any other, line}); it has its first comment with its replies, and resolved (time) and resolved_by when resolved. Review comments are not in the issue's own comments.",
            object(
                with(issue_props(), vec![("review", integer("Review id"))]),
                &["review"],
            ),
        ),
        write_spec(
            "add_review_comment",
            "Comment on a review of the issue's change: a general comment, a comment on a diff line (all of path, side and line), or a reply to a thread (parent: the thread's first comment; a reply takes its thread's line). Mentions work as in any comment. The revision's author, the requested reviewers and the people in the thread are notified. Pass request_id so that a retry adds one comment.",
            object(
                with(
                    issue_props(),
                    vec![
                        ("review", integer("Review id")),
                        ("body", string("The comment, Markdown")),
                        (
                            "parent",
                            integer("Id of the thread's first comment, to reply"),
                        ),
                        ("path", string("File path of the diff line")),
                        (
                            "side",
                            json!({"type": "string", "enum": ["old", "new"], "description": "old for a removed line, new for an added or unchanged one"}),
                        ),
                        ("line", integer("Line number on that side")),
                    ],
                ),
                &["review", "body"],
            ),
            false,
            false,
        ),
        write_spec(
            "edit_review_comment",
            "Replace the body of your own comment on a review (the owner may edit any).",
            object(
                with(
                    issue_props(),
                    vec![
                        ("review", integer("Review id")),
                        ("comment", integer("Comment id")),
                        ("body", string("The new text, Markdown")),
                    ],
                ),
                &["review", "comment", "body"],
            ),
            false,
            true,
        ),
        write_spec(
            "resolve_review_thread",
            "Resolve (resolved true) or reopen (false) the thread a comment of the review is in. Allowed for a requested reviewer, the revision's author, the thread's author and the owner. Setting the state it already has changes nothing.",
            object(
                with(
                    issue_props(),
                    vec![
                        ("review", integer("Review id")),
                        ("comment", integer("Id of any comment in the thread")),
                        (
                            "resolved",
                            json!({"type": "boolean", "description": "true to resolve, false to reopen"}),
                        ),
                    ],
                ),
                &["review", "comment", "resolved"],
            ),
            false,
            true,
        ),
        read_spec(
            "get_change_files",
            "The files one revision of the issue's change changed against the base its run started from: path, status (added, modified, deleted, renamed with the old path, copied, type_changed), lines added and removed (null for a binary file). The newest revision when none is named. Read only.",
            object(
                with(
                    issue_props(),
                    vec![(
                        "revision",
                        string("Revision id from get_change; the newest when left out"),
                    )],
                ),
                &[],
            ),
        ),
        read_spec(
            "get_change_diff",
            "The unified diff between two revisions of the issue's change, per file: path, status, lines added and removed, and the file's hunks. from is a revision id or \"base\" (the default: the base the run of to started from); to is a revision id (the newest by default). A binary file, a file too large to show and text past the size limit carry a note instead of hunks. Read only.",
            object(
                with(
                    issue_props(),
                    vec![
                        ("from", string("Revision id, or \"base\" (the default)")),
                        ("to", string("Revision id; the newest when left out")),
                    ],
                ),
                &[],
            ),
        ),
        read_spec(
            "get_blocks",
            "Why work is blocked: every block the execution gates hold now on an issue (its queued runs, its pending workflow links, and its assigned agent moving it) or on one queued run. Each block has the plain reason, the owning part, whether it clears by itself, and who may lift it. Name the issue, or pass run.",
            object(
                with(
                    issue_props(),
                    vec![("run", integer("Run id, instead of the issue"))],
                ),
                &[],
            ),
        ),
        read_spec(
            "get_inbox",
            "The attention inbox: every open decision that waits for a person (cards to confirm, runs that need a person, workflow links to confirm, workflow limit markers, held cards, ideas with open questions or a proposed breakdown), in the projects you may use. The item holding up the most open cards comes first, then the oldest. Each item has kind, project, subject, number, label, title, link, since, age_ms, reason, blocks, signals, blocked_cards, assignee and deferred_until. `items` wait now, `deferred` are put aside until a later day. Read only: the actions are for people, on the inbox page.",
            object(
                vec![
                    ("project", string("Only items of this project")),
                    (
                        "kind",
                        json!({"type": "string", "description": "Only items with a signal of this kind", "enum": ["confirmation", "needs_person", "coordinator_question", "coordinator_proposal", "run_failed","review_request", "validation_failed", "outside_paths", "link_confirmation","workflow_limit", "held", "idea_questions", "idea_breakdown"]}),
                    ),
                ],
                &[],
            ),
        ),
        read_spec(
            "get_area_map",
            "The project's named areas: each name (@store) is a project context and stands for that context's paths. Names an issue declares are expanded this way when runs are compared. Change them with save_project_context.",
            object(vec![project()], &["project"]),
        ),
        read_spec(
            "list_project_contexts",
            "List the project's contexts and their linked agents. Use the context id to tag an issue.",
            object(vec![project()], &["project"]),
        ),
        write_spec(
            "save_project_context",
            "Create or replace a project context. The owner changes any context. An agent team that may manage its contexts changes the instructions and paths of its own area; its instructions wait for a person's approval.",
            object(
                vec![
                    project(),
                    ("context_id", integer("Existing context id")),
                    ("name", string("Context name")),
                    (
                        "owns",
                        string(
                            "One line saying what the context owns, told to the other contexts too. Absent keeps it.",
                        ),
                    ),
                    (
                        "instructions",
                        string("Project instructions. Absent keeps them."),
                    ),
                    ("archived", boolean("Archive the context")),
                    (
                        "paths",
                        json!({"type": "array", "items": {"type": "string"}, "description": "Paths every task in the context touches, written like issue areas. Absent keeps them."}),
                    ),
                    (
                        "limit_paths",
                        boolean(
                            "Limit changes to these paths (and the project's shared ones). Absent keeps it; a new context starts with it on.",
                        ),
                    ),
                ],
                &["project", "name"],
            ),
            false,
            true,
        ),
        write_spec(
            "set_project_context_agent",
            "Link or unlink an agent and set its model and effort overrides for a project context. Owner only.",
            object(
                vec![
                    project(),
                    ("context_id", integer("Project context id")),
                    ("agent_id", integer("Registered agent id")),
                    ("model", string("Model override")),
                    ("effort", string("Effort override")),
                    ("unlink", boolean("Remove the link")),
                ],
                &["project", "context_id", "agent_id"],
            ),
            false,
            true,
        ),
        read_spec(
            "get_coordinator_notes",
            "Which document the project pinned as its coordinator notes (id, title, size, revision, last change), or null when none is pinned. Read the text with get_document.",
            object(vec![project()], &["project"]),
        ),
        write_spec(
            "pin_coordinator_notes",
            "Pin a document of the project as its coordinator notes, replacing a pinned one (owner only; agents are refused). A coordinator agent's runs start with these notes. An archived document or one of another project is refused.",
            object(
                vec![
                    project(),
                    ("document", integer("Id of the document to pin")),
                ],
                &["project", "document"],
            ),
            false,
            true,
        ),
        write_spec(
            "unpin_coordinator_notes",
            "Remove the project's pinned coordinator notes; the document itself stays (owner only; agents are refused).",
            object(vec![project()], &["project"]),
            false,
            true,
        ),
        write_spec(
            "set_issue_areas",
            "Replace the areas an issue touches. Runs of issues in the same repository whose areas overlap do not start together. An empty list clears them.",
            object(
                with(
                    issue_props(),
                    vec![(
                        "areas",
                        json!({"type": "array", "items": {"type": "string"}, "description": "Folders or files of the repository (crates/aurora-store, docs/api.md) or named areas (@store)"}),
                    )],
                ),
                &["areas"],
            ),
            false,
            true,
        ),
        write_spec(
            "set_card_cycle",
            "Put a card in a cycle that is not closed, or take it out with cycle null. Its unfinished subtasks come with it. The card leaves the cycle it was in; closed cycles keep it. Only the owner may.",
            object(
                with(
                    issue_props(),
                    vec![(
                        "cycle",
                        json!({"type": ["integer", "null"], "description": "Cycle id from list_cycles; null takes the card out"}),
                    )],
                ),
                &["cycle"],
            ),
            false,
            true,
        ),
        write_spec(
            "unlink_issues",
            "Remove a link by its link id (shown by get_issue as link_id).",
            object(
                vec![
                    ("project", string("Project key (or pass issue)")),
                    ("issue", string(ISSUE_HELP)),
                    ("link_id", integer("Link id")),
                ],
                &["link_id"],
            ),
            true,
            true,
        ),
        read_spec(
            "search",
            "Full-text search over issues, comments, documents and ideas. An identifier such as TRK-12 finds the issue directly. Results are paged.",
            object(
                vec![
                    ("q", string("Words to find, or an identifier")),
                    ("project", string("Limit to one project key")),
                    (
                        "kinds",
                        json!({"type": "array", "items": {"type": "string", "enum": ["issue", "comment", "document", "idea"]}, "description": "Limit to these kinds; default all"}),
                    ),
                    (
                        "include_archived",
                        boolean("Include archived issues and documents"),
                    ),
                    ("limit", integer("Hits per page, default 10, at most 50")),
                    ("offset", integer("Hits to skip")),
                ],
                &["q"],
            ),
        ),
        read_spec(
            "list_documents",
            "List the documents of a project as a tree (depth-first, with depth), without bodies.",
            object(
                vec![
                    project(),
                    ("include_archived", boolean("Include archived documents")),
                    ("limit", integer("Default 100, at most 500")),
                    ("offset", integer("Documents to skip")),
                ],
                &["project"],
            ),
        ),
        read_spec(
            "get_document",
            "Read a document: Markdown body, revision number, ancestors, children and links. Pass the revision as base_revision to update_document.",
            object(
                vec![
                    project(),
                    ("id", integer("Document id")),
                    (
                        "max_body_chars",
                        integer("Cut the body after this many characters; default 50000"),
                    ),
                ],
                &["project", "id"],
            ),
        ),
        write_spec(
            "create_document",
            "Create a document (Markdown), optionally under a parent document.",
            object(
                vec![
                    project(),
                    ("title", string("Title, at most 200 characters")),
                    ("body", string("Markdown body, at most 200000 characters")),
                    ("parent", integer("Parent document id")),
                ],
                &["project", "title"],
            ),
            false,
            false,
        ),
        write_spec(
            "update_document",
            "Change a document's title, body or parent; each change of title or body makes a new revision. Pass base_revision (from get_document) so that an edit made meanwhile by someone else is reported as a conflict instead of overwritten.",
            object(
                vec![
                    project(),
                    ("id", integer("Document id")),
                    ("title", string("New title")),
                    (
                        "body",
                        string("New Markdown body (replaces the whole body)"),
                    ),
                    (
                        "parent",
                        nullable_integer("New parent document id; null makes it top-level"),
                    ),
                    (
                        "base_revision",
                        integer("The revision this edit is based on"),
                    ),
                ],
                &["project", "id"],
            ),
            false,
            true,
        ),
        read_spec(
            "list_cycles",
            "List the cycles of a project in their order, each with objective, completion criteria, state and initiative. The owner creates cycles and changes their state.",
            object(
                vec![
                    project(),
                    (
                        "state",
                        json!({"type": "string", "enum": ["planned", "open", "paused", "closed"], "description": "Only this state"}),
                    ),
                ],
                &["project"],
            ),
        ),
        read_spec(
            "get_cycle",
            "Read one cycle: its objective, completion criteria, state and initiative.",
            object(
                vec![project(), ("id", integer("Cycle id"))],
                &["project", "id"],
            ),
        ),
        read_spec(
            "check_cycle",
            "What keeps a cycle from opening, without opening it: cards with no description or team, block circles, and links to cards that are canceled, archived, or neither in the cycle nor done. Returns ready, problems and proposals (the cards that would have to join).",
            object(
                vec![project(), ("id", integer("Cycle id"))],
                &["project", "id"],
            ),
        ),
        read_spec(
            "list_initiatives",
            "List the initiatives of a project with status, target date, progress and health.",
            object(
                vec![
                    project(),
                    (
                        "status",
                        json!({"type": "string", "enum": ["proposed", "planned", "active", "paused", "completed", "canceled"], "description": "Only this status; proposed is a sketch"}),
                    ),
                ],
                &["project"],
            ),
        ),
        read_spec(
            "get_initiative",
            "Read one initiative: its text, version, requirements and open questions, links to other initiatives, documents and issues.",
            initiative_schema(vec![], &[]),
        ),
        write_spec(
            "create_initiative",
            "Create an initiative. With status proposed it is a sketch, which only the owner or an approver can approve; an agent never can.",
            object(
                with(
                    vec![project(), ("name", string("Name, unique in the project"))],
                    initiative_props(),
                ),
                &["project", "name"],
            ),
            false,
            false,
        ),
        write_spec(
            "update_initiative",
            "Change an initiative; only the arguments you pass change, and null clears description and target_date. An agent cannot move a sketch to another status. Once a sketch was approved an agent cannot change the name or text, or set the status to completed or canceled; other statuses and target_date stay open to it.",
            initiative_schema(
                with(vec![("name", string("New name"))], initiative_props()),
                &[],
            ),
            false,
            true,
        ),
        write_spec(
            "add_initiative_requirement",
            "Add a requirement to an initiative; kind question is an open question.",
            initiative_schema(requirement_props(), &["text", "kind"]),
            false,
            false,
        ),
        write_spec(
            "update_initiative_requirement",
            "Change the text, kind or status of an initiative's requirement.",
            initiative_schema(
                with(
                    vec![("requirement_id", integer("Requirement id"))],
                    requirement_props(),
                ),
                &["requirement_id"],
            ),
            false,
            true,
        ),
        write_spec(
            "move_initiative_requirement",
            "Swap an initiative's requirement with the one above or below it; at the end of the list nothing changes.",
            initiative_schema(
                vec![
                    ("requirement_id", integer("Requirement id")),
                    (
                        "direction",
                        json!({"type": "string", "enum": ["up", "down"]}),
                    ),
                ],
                &["requirement_id", "direction"],
            ),
            false,
            false,
        ),
        write_spec(
            "remove_initiative_requirement",
            "Remove a requirement from an initiative.",
            initiative_schema(
                vec![("requirement_id", integer("Requirement id"))],
                &["requirement_id"],
            ),
            true,
            true,
        ),
        write_spec(
            "link_initiatives",
            "Link an initiative to another of the same project, read as 'id depends on to'. Cycles of depends_on or part_of links are refused.",
            initiative_schema(
                vec![
                    (
                        "kind",
                        json!({"type": "string", "enum": ["depends_on", "part_of", "conflicts_with", "refines"]}),
                    ),
                    ("to", integer("Id of the other initiative")),
                ],
                &["kind", "to"],
            ),
            false,
            false,
        ),
        write_spec(
            "unlink_initiatives",
            "Remove a link between initiatives by its link id (shown by get_initiative).",
            initiative_schema(vec![("link_id", integer("Link id"))], &["link_id"]),
            true,
            true,
        ),
        read_spec(
            "list_ideas",
            "List the ideas of a project (free-form items kept apart from issues) with stage and version, and every link between them.",
            object(vec![project()], &["project"]),
        ),
        read_spec(
            "get_idea",
            "Read one idea: text, stage, version, approved version, requirements, links and documents.",
            idea_schema(vec![], &[]),
        ),
        write_spec(
            "create_idea",
            "Create an idea as a draft.",
            object(
                vec![
                    project(),
                    ("title", string("Title, at most 200 characters")),
                    ("body", string("Free text")),
                ],
                &["project", "title"],
            ),
            false,
            false,
        ),
        write_spec(
            "update_idea",
            "Change an idea's title or text; each change raises its version. Agents can change only a draft or proposed idea.",
            idea_schema(
                vec![
                    ("title", string("New title")),
                    ("body", string("New text (replaces the whole text)")),
                ],
                &[],
            ),
            false,
            true,
        ),
        write_spec(
            "move_idea",
            "Move an idea to another stage. Agents move between draft and proposed only; approved, dropped and done need the owner or an approver, and never an agent. The planning stages cannot be set.",
            idea_schema(
                vec![
                    (
                        "stage",
                        json!({"type": "string", "enum": ["draft", "proposed", "approved", "dropped", "done"]}),
                    ),
                    (
                        "version",
                        integer("Refuse the move if the idea was edited after this version"),
                    ),
                ],
                &["stage"],
            ),
            false,
            true,
        ),
        read_spec(
            "get_idea_proposal",
            "Read the current proposal of an idea with what the check found wrong, the auto-accept setting and the cards made from the idea.",
            planning_schema(vec![], &[]),
        ),
        read_spec(
            "get_idea_discovery",
            "Read the discovery reports of an idea, the newest version first: related existing functionality, feasibility, dependencies, alternatives, risks, open questions and rough size.",
            planning_schema(vec![], &[]),
        ),
        write_spec(
            "record_idea_discovery",
            "Record what you found out about an approved idea before proposing a breakdown. Once per version of the idea. For the owner, an approver or the idea's planner run.",
            planning_schema(
                vec![
                    ("version", integer("Version of the idea you read")),
                    (
                        "existing",
                        string("Related functionality the project already has, and where"),
                    ),
                    (
                        "feasibility",
                        string("Whether and how the idea can be built"),
                    ),
                    (
                        "dependencies",
                        json!({"type": "array", "items": {"type": "string"}, "description": "What it needs first"}),
                    ),
                    (
                        "alternatives",
                        json!({"type": "array", "items": {"type": "string"}, "description": "Other ways to reach the goal"}),
                    ),
                    (
                        "risks",
                        json!({"type": "array", "items": {"type": "string"}}),
                    ),
                    (
                        "open_questions",
                        json!({"type": "array", "items": {"type": "string"}}),
                    ),
                    (
                        "size",
                        json!({"type": "string", "enum": ["small", "medium", "large"], "description": "Rough size of the whole idea"}),
                    ),
                ],
                &["version", "existing", "feasibility", "size"],
            ),
            false,
            false,
        ),
        write_spec(
            "ask_idea_questions",
            "Add open questions to an approved idea, which then waits for answers. For the owner, an approver or the idea's planner run.",
            planning_schema(
                vec![
                    ("version", integer("Version of the idea you read")),
                    (
                        "questions",
                        json!({"type": "array", "items": {"type": "string"}, "description": "1 to 20 questions"}),
                    ),
                ],
                &["version", "questions"],
            ),
            false,
            false,
        ),
        write_spec(
            "propose_idea_breakdown",
            "Propose a breakdown of an approved idea, or the difference for one that has cards. It is checked at once. For the owner, an approver or the idea's planner run.",
            planning_schema(
                vec![
                    ("version", integer("Version of the idea you read")),
                    (
                        "tasks",
                        json!({"type": "array", "items": {"type": "object"}, "description": "New tasks: {key, title, goal, done_when, size: small|medium|large, team: name of the team or person that does it, depends_on?: [task key or KEY-n of a card of the project]}"}),
                    ),
                    (
                        "coverage",
                        json!({"type": "array", "items": {"type": "object"}, "description": "{requirement_id, tasks: [task key or KEY-n]}"}),
                    ),
                    (
                        "changes",
                        json!({"type": "array", "items": {"type": "object"}, "description": "New wording for cards of the idea: {card, title?, goal, done_when, depends_on?: [task key or KEY-n]}"}),
                    ),
                    (
                        "removals",
                        json!({"type": "array", "items": {"type": "object"}, "description": "Cards of the idea no longer needed: {card, reason}"}),
                    ),
                ],
                &["version"],
            ),
            false,
            false,
        ),
        read_spec(
            "get_idea_evaluation",
            "Read the evaluation notes of a delivered idea, the newest (current) first, each with its verdicts per requirement and whether a person has confirmed it.",
            idea_schema(vec![], &[]),
        ),
        write_spec(
            "evaluate_idea",
            "Write an evaluation note on an idea whose cards are all finished, or that is confirmed done: how the outcome compares with its requirements. The owner's or an approver's note is confirmed at once; an agent may only propose one from a workflow run with the right plan_ideas, and a person confirms it.",
            idea_schema(
                vec![
                    (
                        "note",
                        string("How the outcome compares with the idea's requirements"),
                    ),
                    (
                        "outcomes",
                        json!({"type": "array", "description": "A verdict per must or should requirement, optional",
                               "items": {"type": "object", "additionalProperties": false,
                                         "required": ["requirement_id", "verdict"],
                                         "properties": {
                                             "requirement_id": {"type": "integer"},
                                             "verdict": {"type": "string", "enum": ["met", "partly_met", "not_met"]},
                                             "remark": {"type": "string"}}}}),
                    ),
                ],
                &["note"],
            ),
            false,
            false,
        ),
        write_spec(
            "confirm_idea_evaluation",
            "Confirm the evaluation note an agent proposed on an idea; it must be the current one. For the owner or an approver, never an agent.",
            idea_schema(
                vec![("evaluation_id", integer("Evaluation id"))],
                &["evaluation_id"],
            ),
            false,
            true,
        ),
        write_spec(
            "accept_idea_proposal",
            "Accept the current proposal of an idea and make its cards. For the owner or an approver, never an agent.",
            planning_schema(
                vec![("proposal_id", integer("Proposal id"))],
                &["proposal_id"],
            ),
            false,
            true,
        ),
        write_spec(
            "refuse_idea_proposal",
            "Decline the current proposal of an idea with a reason, sending it back to planning. For the owner or an approver, never an agent.",
            planning_schema(
                vec![
                    ("proposal_id", integer("Proposal id")),
                    ("reason", string("Why")),
                ],
                &["proposal_id", "reason"],
            ),
            false,
            false,
        ),
        write_spec(
            "decide_idea_open_tasks",
            "Answer what happens to the open cards of a dropped idea. For the owner or an approver, never an agent.",
            idea_schema(
                vec![
                    (
                        "choice",
                        json!({"type": "string", "enum": ["keep", "park", "remove"]}),
                    ),
                    (
                        "tasks",
                        json!({"type": "array", "items": {"type": "integer"}, "description": "Card numbers; omit for all"}),
                    ),
                ],
                &["choice"],
            ),
            true,
            true,
        ),
        write_spec(
            "add_idea_requirement",
            "Add a requirement to an idea.",
            idea_schema(requirement_props(), &["text", "kind"]),
            false,
            false,
        ),
        write_spec(
            "update_idea_requirement",
            "Change a requirement's text, kind or status.",
            idea_schema(
                with(
                    vec![("requirement_id", integer("Requirement id"))],
                    requirement_props(),
                ),
                &["requirement_id"],
            ),
            false,
            true,
        ),
        write_spec(
            "remove_idea_requirement",
            "Remove a requirement from an idea.",
            idea_schema(
                vec![("requirement_id", integer("Requirement id"))],
                &["requirement_id"],
            ),
            true,
            true,
        ),
        write_spec(
            "link_ideas",
            "Link an idea to another of the same project, read as 'number depends on to'. Cycles of depends_on or part_of links are refused.",
            idea_schema(
                vec![
                    (
                        "kind",
                        json!({"type": "string", "enum": ["depends_on", "part_of", "conflicts_with", "refines"]}),
                    ),
                    ("to", integer("Number of the other idea")),
                ],
                &["kind", "to"],
            ),
            false,
            false,
        ),
        write_spec(
            "unlink_ideas",
            "Remove a link between ideas by its link id (shown by get_idea).",
            idea_schema(vec![("link_id", integer("Link id"))], &["link_id"]),
            true,
            true,
        ),
        write_spec(
            "attach_idea_document",
            "Attach a document of the same project to an idea.",
            idea_schema(
                vec![("document_id", integer("Document id"))],
                &["document_id"],
            ),
            false,
            false,
        ),
        write_spec(
            "detach_idea_document",
            "Detach a document from an idea by its link id (shown by get_idea).",
            idea_schema(vec![("link_id", integer("Link id"))], &["link_id"]),
            true,
            true,
        ),
        read_spec(
            "list_idea_approvers",
            "The people who may approve the ideas of a project besides the owner.",
            object(vec![project()], &["project"]),
        ),
        write_spec(
            "set_idea_approver",
            "Give or take back a person's permission to approve a project's ideas. Owner only.",
            object(
                vec![
                    project(),
                    ("user_id", integer("User id of a person")),
                    ("approver", boolean("True to give, false to take back")),
                ],
                &["project", "user_id", "approver"],
            ),
            false,
            true,
        ),
        read_spec(
            "get_current_user",
            "Who you are: the user of the API key, its role and the key's scope.",
            object(vec![], &[]),
        ),
        read_spec(
            "list_contexts",
            "List an agent's contexts (named, stored sessions): status, instructions with version and author, last use, and whether a session is saved. The saved session itself is never shown. Defaults to your own agent entry.",
            object(
                vec![
                    (
                        "agent",
                        integer("Registry id of the agent; default your own"),
                    ),
                    ("archived", boolean("Include archived contexts")),
                ],
                &[],
            ),
        ),
        write_spec(
            "create_context",
            "Create a named context for an agent, optionally with instructions for the runs that use it. An agent may only do this for itself and only when its registry entry allows it.",
            object(
                vec![
                    (
                        "agent",
                        integer("Registry id of the agent; default your own"),
                    ),
                    (
                        "name",
                        string("Name, unique per agent, at most 100 characters"),
                    ),
                    (
                        "instructions",
                        string("Instructions text, at most 20000 characters"),
                    ),
                ],
                &["name"],
            ),
            false,
            false,
        ),
        write_spec(
            "update_context",
            "Rename a context or change its instructions; each change of the instructions raises their version.",
            object(
                vec![
                    ("id", integer("Context id")),
                    ("name", string("New name")),
                    (
                        "instructions",
                        string("New instructions (replaces the text)"),
                    ),
                ],
                &["id"],
            ),
            false,
            true,
        ),
        write_spec(
            "reset_context",
            "Drop a context's saved session so the next run in it starts fresh. Instructions stay.",
            object(vec![("id", integer("Context id"))], &["id"]),
            true,
            true,
        ),
        write_spec(
            "approve_context_instructions",
            "A person approves the instructions an agent wrote for a context, so runs may be told them. Agents are refused. Pass the version you read: it is refused when the instructions changed since.",
            object(
                vec![
                    ("id", integer("Context id")),
                    ("version", integer("The instructions version approved")),
                ],
                &["id", "version"],
            ),
            true,
            true,
        ),
        write_spec(
            "archive_context",
            "Archive a context and drop its saved session.",
            object(vec![("id", integer("Context id"))], &["id"]),
            true,
            true,
        ),
        read_spec(
            "get_context_rules",
            "An agent's context rules: an ordered list (first match wins) that maps an issue to a context name, and the default context name. Defaults to your own agent entry.",
            object(
                vec![(
                    "agent",
                    integer("Registry id of the agent; default your own"),
                )],
                &[],
            ),
        ),
        write_spec(
            "set_context_rules",
            "Replace an agent's context rules and default context name. A rule has `kind` (label or issue_type), `value` (the label or type name, any case) and `context` (the context name; created empty the first time a run needs it). An agent may only do this for itself and only when its registry entry allows it.",
            object(
                vec![
                    (
                        "agent",
                        integer("Registry id of the agent; default your own"),
                    ),
                    (
                        "rules",
                        json!({
                            "type": "array",
                            "description": "Ordered rules, first match wins; at most 50",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "kind": { "type": "string", "enum": ["label", "issue_type"] },
                                    "value": { "type": "string" },
                                    "context": { "type": "string" },
                                },
                                "required": ["kind", "value", "context"],
                            },
                        }),
                    ),
                    (
                        "default_context",
                        string("Context name for an issue no rule matches; omit for none"),
                    ),
                ],
                &["rules"],
            ),
            false,
            true,
        ),
        read_spec(
            "list_agents",
            "List the registered agents with their name, description, triggers (on_assign, on_mention), enabled flag, limits and allowed projects. Never their command line. Assign an issue to an agent's user or mention it with @name to wake it.",
            object(vec![], &[]),
        ),
        read_spec(
            "list_teams",
            "List the teams, the ones cards are given to: agent teams and teams of people, each with its sort, description, duty, members and areas. Give a card to one by its user_id or name with update_issue; @name in a comment mentions it (an agent team is woken, the members of a human team are notified).",
            object(vec![], &[]),
        ),
        read_spec(
            "get_team",
            "Read one team with its members and areas.",
            object(vec![("team", team_schema())], &["team"]),
        ),
        read_spec(
            "get_brief",
            "The brief of a card: the rules and ownership of its area (the card's, else its team's), the project rules, the card with its comments and links, what to check and how to report. Read it before you do a card of your human team: Aurora starts no run for one.",
            object(issue_props(), &[]),
        ),
        write_spec(
            "save_team",
            "Make a team (leave out team, give sort) or change one (give team; only the fields you pass change, members and areas replace the whole list). Owner only. A human team takes name, description, duty, members and areas. An agent team is made from name, command and the other agent fields; changing it takes description, duty and areas.",
            object(
                vec![
                    ("team", team_schema()),
                    (
                        "sort",
                        json!({"type": "string", "enum": ["agent", "human"]}),
                    ),
                    ("name", string("A name that can be written as @name")),
                    ("description", string("What the team owns or does")),
                    ("duty", json!({"type": "string", "enum": ["owner", "role"]})),
                    (
                        "members",
                        json!({"type": "array", "items": {"type": ["integer", "string"]}, "description": "People, by user id or name"}),
                    ),
                    (
                        "areas",
                        json!({"type": "array", "items": {"type": "integer"}, "description": "Context ids"}),
                    ),
                    ("command", string("Agent team: the program to run")),
                    (
                        "args",
                        json!({"type": "array", "items": {"type": "string"}}),
                    ),
                    (
                        "projects",
                        json!({"type": "array", "items": {"type": "string"}, "description": "Agent team: allowed project keys"}),
                    ),
                    ("model", string("Agent team: model")),
                    ("instructions", string("Agent team: standing instructions")),
                    ("work_dir", string("Agent team: working folder")),
                    ("role", string("Agent team: role")),
                    ("on_assign", boolean("Agent team: start when assigned")),
                    ("on_mention", boolean("Agent team: start when mentioned")),
                    ("enabled", boolean("Agent team: enabled")),
                    ("max_concurrent", integer("Agent team: runs at once")),
                    (
                        "timeout_seconds",
                        integer("Agent team: time limit of a run"),
                    ),
                ],
                &[],
            ),
            false,
            false,
        ),
        read_spec(
            "get_usage",
            "What agent runs used over a period of UTC days: totals and a breakdown per project, per agent and per day, each with the run count, input and output tokens, working time (start to end, not the time queued), reported cost and how many runs were stopped by the model provider's usage limit (limit_hits). Tokens and cost cover only runs whose agent reported them (runs_with_tokens, runs_with_cost say how many). Counted by the day a run ended; default is the last 30 days.",
            object(
                vec![
                    (
                        "from",
                        string("First UTC day, YYYY-MM-DD; default 29 days before `to`"),
                    ),
                    ("to", string("Last UTC day, inclusive; default today")),
                ],
                &[],
            ),
        ),
        read_spec(
            "list_runs",
            "Agent runs, newest first, each with how it ended: `outcome` (success, failed, interrupted, canceled, stopped_by_budget, needs_person, limit_reached; null while it is not finished), `outcome_reason` and `outcome_detail` (the question the agent asked, refused actions, the limit's reset time, and for a working copy the repository state before and after, with `uncommitted`). Never the first message or the output.",
            object(
                vec![
                    ("issue", string("Only runs of this issue, KEY-n")),
                    ("project", string("Only runs of this project")),
                    ("outcome", string("Only runs that ended this way")),
                    ("limit", integer("Default 50, at most 200")),
                    ("offset", integer("How many to skip")),
                ],
                &[],
            ),
        ),
        read_spec(
            "get_run",
            "One agent run with its outcome and evidence, as in list_runs.",
            object(vec![("id", integer("Run id"))], &["id"]),
        ),
        read_spec(
            "update_plan",
            "Keep a short plan of the task you are working on: call it once you know the steps, and again each time a step starts or ends, with the whole list each time. People see the plan and the step you are on while the run goes. At most 50 steps; keep exactly one step in_progress while working.",
            object(
                vec![(
                    "plan",
                    json!({
                        "type": "array",
                        "description": "Every step, in order",
                        "items": {
                            "type": "object",
                            "properties": {
                                "step": { "type": "string", "description": "What the step does, in a few words" },
                                "status": { "type": "string", "enum": ["pending", "in_progress", "completed"] }
                            },
                            "required": ["step", "status"]
                        }
                    }),
                )],
                &["plan"],
            ),
        ),
        read_spec(
            "list_automations",
            "List the automation rules of a project (when an event happens, if a condition holds, then do actions): name, on or off, trigger, condition, actions and the last firing. See docs/automations.md for the condition grammar.",
            object(vec![project()], &["project"]),
        ),
        read_spec(
            "get_automation",
            "One automation rule of a project.",
            object(
                vec![project(), ("id", integer("Rule id"))],
                &["project", "id"],
            ),
        ),
        write_spec(
            "create_automation",
            "Create an automation rule. `trigger` is an event kind (issue.created, issue.updated, issue.moved, issue.archived, issue.unarchived, comment.created, link.added, link.removed, run.finished, run.limit_hit, initiative.completed). `condition` is an object ({} or omitted: always); `actions` is a list of 1 to 5 of {kind: move|assign|add_label|remove_label|comment|start_agent|create_card, ...}. On initiative.completed, which has no card, actions that need a card must follow a create_card {title, column_id, type_id?, in_initiative?} and act on the card it made. Allowed for people, and for an agent whose registry entry has manage_automations and which is registered for the project.",
            object(
                vec![
                    project(),
                    (
                        "name",
                        string("Rule name, unique in the project, at most 80 characters"),
                    ),
                    ("trigger", string("The event kind the rule reacts to")),
                    (
                        "condition",
                        json!({"type": "object", "description": "all/any/not over {field, op, value} comparisons; {} always matches"}),
                    ),
                    (
                        "actions",
                        json!({"type": "array", "items": {"type": "object"}, "description": "1 to 5 actions, applied in order"}),
                    ),
                    ("enabled", boolean("Start turned on; default true")),
                ],
                &["project", "name", "trigger", "actions"],
            ),
            false,
            false,
        ),
        write_spec(
            "update_automation",
            "Change an automation rule; only the fields you pass change. `condition: {}` clears the condition.",
            object(
                vec![
                    project(),
                    ("id", integer("Rule id")),
                    ("name", string("New name")),
                    ("trigger", string("New trigger event kind")),
                    (
                        "condition",
                        json!({"type": "object", "description": "New condition; {} clears it"}),
                    ),
                    (
                        "actions",
                        json!({"type": "array", "items": {"type": "object"}, "description": "New action list (replaces all)"}),
                    ),
                ],
                &["project", "id"],
            ),
            false,
            true,
        ),
        write_spec(
            "enable_automation",
            "Turn a rule on. It starts from now: events from while it was off are not replayed.",
            object(
                vec![project(), ("id", integer("Rule id"))],
                &["project", "id"],
            ),
            false,
            true,
        ),
        write_spec(
            "disable_automation",
            "Turn a rule off. It never fires while off.",
            object(
                vec![project(), ("id", integer("Rule id"))],
                &["project", "id"],
            ),
            false,
            true,
        ),
        write_spec(
            "delete_automation",
            "Delete a rule. Its firing log stays.",
            object(
                vec![project(), ("id", integer("Rule id"))],
                &["project", "id"],
            ),
            true,
            true,
        ),
        read_spec(
            "list_automation_firings",
            "The firing log of a project, newest first: which rule fired on which event, with the outcome (fired, refused, failed), the reason and the actions applied.",
            object(
                vec![
                    project(),
                    ("rule", integer("Only this rule")),
                    (
                        "before",
                        integer("Firing id: only older firings, to page back"),
                    ),
                    ("limit", integer("1 to 200, default 50")),
                ],
                &["project"],
            ),
        ),
        read_spec(
            "list_workflows",
            "List the agent workflows of a project with their whole definitions, version and whether each is on. Allowed for people, and for an agent whose registry entry has manage_workflows and which is registered for the project. See docs/workflows.md.",
            object(vec![project()], &["project"]),
        ),
        read_spec(
            "get_workflow",
            "One agent workflow of a project, by name.",
            object(
                vec![project(), ("name", string("Workflow name"))],
                &["project", "name"],
            ),
        ),
        read_spec(
            "list_workflow_activity",
            "What the links of one agent workflow did or wait to do, newest first: each firing with its card, action, state (pending, waiting, fired, skipped_stale, refused, stopped_limit, rejected, failed) and reason. Allowed for whoever may read the workflow.",
            object(
                vec![
                    project(),
                    ("name", string("Workflow name")),
                    (
                        "before",
                        integer("Firing id: only older firings, to page back"),
                    ),
                    ("limit", integer("1 to 200, default 50")),
                ],
                &["project", "name"],
            ),
        ),
        read_spec(
            "validate_workflow",
            "Check a workflow definition without saving it: every problem with its path, and the definition with its defaults filled in.",
            object(vec![project(), definition()], &["project", "definition"]),
        ),
        write_spec(
            "create_workflow",
            "Save a new agent workflow, turned off. `definition` has name, budget, nodes and links (see docs/workflows.md); it is refused with every problem listed.",
            object(vec![project(), definition()], &["project", "definition"]),
            false,
            false,
        ),
        read_spec(
            "export_workflow_template",
            "A workflow as a template, one JSON document to import into any project: agents are left as roles, ids become names, and no keys, runs or ids of this project are in it (see docs/workflows.md).",
            object(
                vec![
                    project(),
                    ("name", string("Workflow name")),
                    (
                        "template_name",
                        string("Template name; default: the workflow's"),
                    ),
                    (
                        "version",
                        integer("Template version; default: the workflow's"),
                    ),
                    ("description", string("Default: the workflow's")),
                ],
                &["project", "name"],
            ),
        ),
        write_spec(
            "import_workflow_template",
            "Save a workflow template as a new workflow of a project, turned off. Refused until every role of the template has an agent. A newer version of a template already imported is only offered, with the differences, until sent with `update`.",
            object(
                vec![
                    project(),
                    (
                        "template",
                        json!({"type": ["object", "string"], "description": "The document export_workflow_template gave, or \"starter\", \"batch-check\" or \"card-webhook\" for one shipped with Aurora"}),
                    ),
                    (
                        "roles",
                        json!({"type": "object", "description": "By role: an agent's name, or {\"create\": {name, command, ..}} to register one (owner only)"}),
                    ),
                    (
                        "webhooks",
                        json!({"type": "object", "description": "For each webhook the template names: the project's webhook to send to. A workflow that sends is saved by the owner only"}),
                    ),
                    ("name", string("Workflow name; default: the template's")),
                    (
                        "plan_document",
                        integer("Planning document id; needed when the template has a plan"),
                    ),
                    (
                        "update",
                        integer("Apply an offered update: the workflow version the offer showed"),
                    ),
                ],
                &["project", "template"],
            ),
            false,
            false,
        ),
        write_spec(
            "update_workflow",
            "Replace the definition of a workflow. `version` is the version you read; the edit is refused if it changed since. Only a person may edit a workflow that is on.",
            object(
                vec![
                    project(),
                    ("name", string("Workflow name")),
                    ("version", integer("The version this edit starts from")),
                    definition(),
                ],
                &["project", "name", "version", "definition"],
            ),
            false,
            true,
        ),
        write_spec(
            "enable_workflow",
            "Turn a workflow on, which authorises its agents. Only a person may do this.",
            object(
                vec![project(), ("name", string("Workflow name"))],
                &["project", "name"],
            ),
            false,
            true,
        ),
        write_spec(
            "disable_workflow",
            "Turn a workflow off. It does nothing while off.",
            object(
                vec![project(), ("name", string("Workflow name"))],
                &["project", "name"],
            ),
            false,
            true,
        ),
        write_spec(
            "pause_workflow",
            "Pause a workflow that is on, with a reason: until resumed it starts no run and creates or moves no card, and keeps its triggers. Runs that are going finish.",
            object(
                vec![
                    project(),
                    ("name", string("Workflow name")),
                    ("reason", string("Why, 1-500 characters")),
                ],
                &["project", "name", "reason"],
            ),
            false,
            true,
        ),
        write_spec(
            "resume_workflow",
            "End the pause of a workflow. An agent may end only a pause an agent made, never a person's or an automatic one. Answers with the held link actions, queued runs and the changes made while paused; each action is then decided against the board as it is.",
            object(
                vec![project(), ("name", string("Workflow name"))],
                &["project", "name"],
            ),
            false,
            true,
        ),
        write_spec(
            "delete_workflow",
            "Delete a workflow. Only a person may delete one that is on.",
            object(
                vec![project(), ("name", string("Workflow name"))],
                &["project", "name"],
            ),
            true,
            true,
        ),
        read_spec(
            "list_webhooks",
            "List the webhooks of a project (people who own the project, and extensions with webhooks.manage): name, URL, subscribed event kinds, on or off, why it was switched off, waiting deliveries. The secret is never listed. Agents cannot use webhooks. See docs/webhooks.md.",
            object(vec![project()], &["project"]),
        ),
        read_spec(
            "get_webhook",
            "One webhook of a project. The secret is never shown.",
            object(
                vec![project(), ("id", integer("Webhook id"))],
                &["project", "id"],
            ),
        ),
        write_spec(
            "create_webhook",
            "Create a webhook that sends events of the project to a URL (owner only). `kinds` names the event kinds to send: exact (issue.moved) or a family (issue.*); there is no default, and an empty list makes a webhook only workflow blocks send to. The URL is https; plain http only for hosts the server's owner allowed. localhost and private addresses are refused unless the owner allowed the host. The answer carries the signing `secret`, shown once: a repeated call with the same request_id does not show it again.",
            object(
                vec![
                    project(),
                    (
                        "name",
                        string("Name, unique in the project, at most 80 characters"),
                    ),
                    ("url", string("Where to send events, https://...")),
                    (
                        "kinds",
                        json!({"type": "array", "items": {"type": "string"}, "description": "Event kinds or families to send, e.g. [\"issue.moved\", \"comment.*\"]"}),
                    ),
                    ("enabled", boolean("Start turned on; default true")),
                ],
                &["project", "name", "url", "kinds"],
            ),
            false,
            false,
        ),
        write_spec(
            "update_webhook",
            "Change a webhook (owner only); only the fields you pass change.",
            object(
                vec![
                    project(),
                    ("id", integer("Webhook id")),
                    ("name", string("New name")),
                    ("url", string("New URL")),
                    (
                        "kinds",
                        json!({"type": "array", "items": {"type": "string"}, "description": "New list of event kinds or families (replaces all)"}),
                    ),
                ],
                &["project", "id"],
            ),
            false,
            true,
        ),
        write_spec(
            "enable_webhook",
            "Turn a webhook on (owner only). It starts from now: events from while it was off are not sent.",
            object(
                vec![project(), ("id", integer("Webhook id"))],
                &["project", "id"],
            ),
            false,
            true,
        ),
        write_spec(
            "disable_webhook",
            "Turn a webhook off (owner only). It sends nothing while off.",
            object(
                vec![project(), ("id", integer("Webhook id"))],
                &["project", "id"],
            ),
            false,
            true,
        ),
        write_spec(
            "delete_webhook",
            "Delete a webhook and its delivery log (owner only). Refused while a workflow sends to it, unless `force` is true.",
            object(
                vec![
                    project(),
                    ("id", integer("Webhook id")),
                    ("force", boolean("Delete even though workflows send to it")),
                ],
                &["project", "id"],
            ),
            true,
            true,
        ),
        read_spec(
            "list_webhook_deliveries",
            "The delivery log of a webhook, newest first: each delivery with its state (pending, delivered, failed), number of tries and last try. Pass `delivery` to get one delivery with every try (time, outcome, HTTP status, duration, the start of the answer, error).",
            object(
                vec![
                    project(),
                    ("id", integer("Webhook id")),
                    (
                        "delivery",
                        integer("One delivery id: returns it with every try"),
                    ),
                    (
                        "state",
                        string("Only deliveries in this state: pending, delivered or failed"),
                    ),
                    (
                        "before",
                        integer("Delivery id: only older deliveries, to page back"),
                    ),
                    ("limit", integer("1 to 200, default 50")),
                ],
                &["project", "id"],
            ),
        ),
    ]
}

fn specs() -> &'static [Spec] {
    static SPECS: OnceLock<Vec<Spec>> = OnceLock::new();
    SPECS.get_or_init(build_specs)
}

/// The `tools` array of `tools/list`.
pub fn definitions() -> Vec<Value> {
    specs().iter().map(Spec::definition).collect()
}

// ---- arguments ----

/// The arguments object, read key by key; what is left over is an error.
struct Args {
    map: Map<String, Value>,
}

fn expected(key: &str, what: &str) -> String {
    format!("argument `{key}` must be {what}")
}

fn as_string(key: &str, value: Value) -> Result<String, String> {
    match value {
        Value::String(text) => Ok(text),
        _ => Err(expected(key, "a string")),
    }
}

fn as_i64(key: &str, value: Value) -> Result<i64, String> {
    match &value {
        Value::Number(n) => n.as_i64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
    .ok_or_else(|| expected(key, "an integer"))
}

impl Args {
    fn new(value: Value) -> Result<Args, String> {
        match value {
            Value::Object(map) => Ok(Args { map }),
            _ => Err("arguments must be a JSON object".into()),
        }
    }

    fn take(&mut self, key: &str) -> Option<Value> {
        self.map.remove(key)
    }

    fn opt_str(&mut self, key: &str) -> Result<Option<String>, String> {
        match self.take(key) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => as_string(key, value).map(Some),
        }
    }

    fn req_str(&mut self, key: &str) -> Result<String, String> {
        self.opt_str(key)?
            .ok_or_else(|| format!("argument `{key}` is required"))
    }

    fn opt_i64(&mut self, key: &str) -> Result<Option<i64>, String> {
        match self.take(key) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => as_i64(key, value).map(Some),
        }
    }

    fn req_i64(&mut self, key: &str) -> Result<i64, String> {
        self.opt_i64(key)?
            .ok_or_else(|| format!("argument `{key}` is required"))
    }

    fn opt_bool(&mut self, key: &str) -> Result<Option<bool>, String> {
        match self.take(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Bool(b)) => Ok(Some(b)),
            Some(_) => Err(expected(key, "true or false")),
        }
    }

    /// Absent stays `None`, `null` is `Some(None)`: PATCH semantics.
    fn patch<T>(
        &mut self,
        key: &str,
        convert: impl FnOnce(&str, Value) -> Result<T, String>,
    ) -> Result<Option<Option<T>>, String> {
        match self.take(key) {
            None => Ok(None),
            Some(Value::Null) => Ok(Some(None)),
            Some(value) => convert(key, value).map(|v| Some(Some(v))),
        }
    }

    fn finish(self) -> Result<(), String> {
        if self.map.is_empty() {
            return Ok(());
        }
        let mut names: Vec<&str> = self.map.keys().map(String::as_str).collect();
        names.sort_unstable();
        Err(format!(
            "unknown argument(s): {}; see the tool's inputSchema",
            names.join(", ")
        ))
    }
}

fn parse_identifier(text: &str) -> Result<(String, i64), String> {
    text.trim()
        .rsplit_once('-')
        .and_then(|(key, number)| Some((key.to_string(), number.parse::<i64>().ok()?)))
        .filter(|(key, _)| !key.is_empty())
        .ok_or_else(|| format!("{text:?} is not an issue identifier like TRK-12"))
}

struct IssueRef {
    key: String,
    number: i64,
}

fn take_issue(args: &mut Args) -> Result<IssueRef, String> {
    let issue = args.opt_str("issue")?;
    let project = args.opt_str("project")?;
    let number = args.opt_i64("number")?;
    match issue {
        Some(text) => {
            let (key, parsed) = parse_identifier(&text)?;
            if project.as_ref().is_some_and(|p| *p != key) || number.is_some_and(|n| n != parsed) {
                return Err(format!(
                    "issue {text} contradicts project/number; pass only issue"
                ));
            }
            Ok(IssueRef {
                key,
                number: parsed,
            })
        }
        None => match (project, number) {
            (Some(key), Some(number)) => Ok(IssueRef { key, number }),
            _ => Err("name the issue with `issue` (KEY-n) or with `project` and `number`".into()),
        },
    }
}

/// The project of tools that address a comment or a link: `project`, or the
/// project part of `issue`.
fn take_project_or_issue(args: &mut Args) -> Result<String, String> {
    let project = args.opt_str("project")?;
    let issue = args.opt_str("issue")?;
    match (project, issue) {
        (Some(key), _) => Ok(key),
        (None, Some(text)) => parse_identifier(&text).map(|(key, _)| key),
        (None, None) => Err("pass `project` (or `issue`)".into()),
    }
}

fn issue_number_in(key: &str, value: Value) -> Result<i64, String> {
    let target: LinkTarget = serde_json::from_value(value)
        .map_err(|_| "expected an issue number or KEY-n".to_string())?;
    target
        .number_in(key)
        .map_err(|err| err.message().to_string())
}

fn take_issue_number(args: &mut Args, name: &str, key: &str) -> Result<Option<i64>, String> {
    args.take(name)
        .filter(|v| !v.is_null())
        .map(|v| issue_number_in(key, v).map_err(|e| format!("argument `{name}`: {e}")))
        .transpose()
}

enum ColumnSel {
    Id(i64),
    Name(String),
    State(StateType),
}

fn parse_state(text: &str) -> Result<StateType, String> {
    StateType::parse(text).ok_or_else(|| {
        format!("unknown state_type {text}; use backlog, unstarted, started, completed or canceled")
    })
}

fn take_column(args: &mut Args) -> Result<Option<ColumnSel>, String> {
    let id = args.opt_i64("column_id")?;
    let name = args.opt_str("column")?;
    let state = args.opt_str("state_type")?;
    match (id, name, state) {
        (None, None, None) => Ok(None),
        (Some(id), None, None) => Ok(Some(ColumnSel::Id(id))),
        (None, Some(name), None) => Ok(Some(ColumnSel::Name(name))),
        (None, None, Some(state)) => Ok(Some(ColumnSel::State(parse_state(&state)?))),
        _ => Err("give only one of column_id, column and state_type".into()),
    }
}

enum Named {
    Id(i64),
    Name(String),
}

fn as_named(key: &str, value: Value) -> Result<Named, String> {
    match value {
        Value::String(text) => Ok(text.trim().parse().map_or(Named::Name(text), Named::Id)),
        Value::Number(n) => n
            .as_i64()
            .map(Named::Id)
            .ok_or_else(|| expected(key, "ids or names")),
        _ => Err(expected(key, "ids or names")),
    }
}

fn take_labels(args: &mut Args) -> Result<Option<Vec<Named>>, String> {
    match args.take("labels") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .into_iter()
            .map(|item| as_named("labels", item))
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(expected("labels", "an array of label ids or names")),
    }
}

// ---- resolving names inside the caller's transaction ----

fn rejected(reason: String) -> StoreError {
    StoreError::from(Rejection::Invalid(reason))
}

fn resolve_column(conn: &Connection, key: &str, sel: ColumnSel) -> Result<i64, StoreError> {
    let columns = projects::list_columns(conn, key)?;
    let listing = || {
        columns
            .iter()
            .map(|c| format!("{} (id {}, {})", c.name, c.id, c.state_type.as_str()))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let found = match &sel {
        ColumnSel::Id(id) => columns.iter().find(|c| c.id == *id),
        ColumnSel::Name(name) => columns.iter().find(|c| c.name.eq_ignore_ascii_case(name)),
        ColumnSel::State(state) => columns.iter().find(|c| c.state_type == *state),
    };
    found.map(|c| c.id).ok_or_else(|| {
        rejected(format!(
            "no such column in {key}; its columns are: {}",
            listing()
        ))
    })
}

fn resolve_type(conn: &Connection, key: &str, name: &str) -> Result<i64, StoreError> {
    let types = projects::list_issue_types(conn, key)?;
    types
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case(name))
        .map(|t| t.id)
        .ok_or_else(|| {
            let names: Vec<&str> = types.iter().map(|t| t.name.as_str()).collect();
            rejected(format!(
                "{key} has no issue type {name:?}; its types are: {}",
                names.join(", ")
            ))
        })
}

fn resolve_labels(
    conn: &Connection,
    key: &str,
    wanted: Vec<Named>,
) -> Result<Vec<i64>, StoreError> {
    let labels = projects::list_labels(conn, key)?;
    wanted
        .into_iter()
        .map(|item| match item {
            Named::Id(id) => Ok(id),
            Named::Name(name) => labels
                .iter()
                .find(|l| l.name.eq_ignore_ascii_case(&name))
                .map(|l| l.id)
                .ok_or_else(|| {
                    let names: Vec<&str> = labels.iter().map(|l| l.name.as_str()).collect();
                    rejected(format!(
                        "{key} has no label {name:?}; its labels are: {}",
                        names.join(", ")
                    ))
                }),
        })
        .collect()
}

fn resolve_user(conn: &Connection, name: &str) -> Result<i64, StoreError> {
    auth::list_users(conn)?
        .into_iter()
        .find(|u| u.name.eq_ignore_ascii_case(name) && !u.disabled)
        .map(|u| u.id)
        .ok_or_else(|| rejected(format!("no user named {name:?}")))
}

// ---- results ----

fn describe(err: StoreError) -> String {
    match err {
        StoreError::Rejected(Rejection::NotFound(what)) => {
            format!("{what} not found; check the project key, number or id")
        }
        StoreError::Rejected(Rejection::Conflict(reason)) => format!("conflict: {reason}"),
        StoreError::Rejected(Rejection::Invalid(reason)) => format!("invalid: {reason}"),
        StoreError::Rejected(Rejection::Forbidden(reason)) => format!("not allowed: {reason}"),
        StoreError::Rejected(Rejection::Unauthorized(reason)) => reason,
        StoreError::Rejected(refused @ Rejection::CycleNotReady(_)) => {
            format!("conflict: {refused}")
        }
        other => {
            tracing::error!(error = %other, "store operation failed in an MCP tool");
            "internal error; nothing was reported back, try again".to_string()
        }
    }
}

fn js<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn made(summary: impl Into<String>, data: Value) -> Done {
    let data = if data.is_object() {
        data
    } else {
        json!({ "result": data })
    };
    Done {
        summary: summary.into(),
        data,
        replayed: false,
    }
}

fn done(summary: impl Into<String>, data: Value) -> Outcome {
    Ok(made(summary, data))
}

fn text_block(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

fn render(outcome: Outcome) -> Value {
    match outcome {
        Ok(Done {
            summary,
            data,
            replayed,
        }) => {
            let mut result = json!({
                "content": [text_block(&summary), text_block(&data.to_string())],
                "structuredContent": data,
                "isError": false,
            });
            if replayed {
                result["_meta"] = json!({ "idempotent_replay": true });
            }
            result
        }
        Err(message) => error_result(&message),
    }
}

/// The `request_id` argument of a write tool, with the call's fingerprint:
/// the tool and every other argument, so the same id with other arguments is
/// refused. `Ok(None)` when no id was passed.
fn take_request_key(
    principal: &Principal,
    name: &str,
    arguments: &mut Value,
) -> Result<Option<RequestKey>, String> {
    let Some(map) = arguments.as_object_mut() else {
        return Ok(None);
    };
    let id = match map.remove("request_id") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(id)) => id,
        Some(_) => return Err(expected("request_id", "a string")),
    };
    let canonical = serde_json::to_vec(&*map).unwrap_or_default();
    RequestKey::new(
        principal.user_id,
        &id,
        &[b"MCP", name.as_bytes(), &canonical],
    )
    .map(Some)
    .map_err(|rejection| describe(rejection.into()))
}

/// Runs a changing tool in one transaction. With a request id the id is
/// checked first and recorded together with the result before the commit, so
/// a repeated call returns the first result and changes nothing; a failed
/// call is not recorded.
async fn write_tool<F>(store: &Store, key: Option<RequestKey>, change: F) -> Outcome
where
    F: FnOnce(&Transaction<'_>) -> Result<Done, StoreError> + Send + 'static,
{
    write_tool_hiding(store, key, None, change).await
}

/// Like [`write_tool`], for a result that carries a one-time secret in the
/// top-level field `hide`: the call answers with it, the request log keeps the
/// result with that field `null`, so a repeat can only say it was shown once.
async fn write_tool_hiding<F>(
    store: &Store,
    key: Option<RequestKey>,
    hide: Option<&'static str>,
    change: F,
) -> Outcome
where
    F: FnOnce(&Transaction<'_>) -> Result<Done, StoreError> + Send + 'static,
{
    let now = now_millis();
    let retention = store.request_retention();
    let run = store
        .write(move |tx| {
            request_log::run(tx, key.as_ref(), now, retention, || {
                let done = change(tx)?;
                let body = json!({ "summary": done.summary, "data": done.data }).to_string();
                let Some(field) = hide else {
                    return Ok(Reply::new(200, body));
                };
                let mut kept = json!({ "summary": done.summary, "data": done.data });
                if let Some(data) = kept.get_mut("data").and_then(Value::as_object_mut) {
                    data.insert(field.into(), Value::Null);
                    data.insert("secret_replayed".into(), Value::Bool(true));
                    data.insert(
                        "message".into(),
                        Value::String(
                            "This call was already applied; the secret was shown once, with the first answer".into(),
                        ),
                    );
                }
                Ok(Reply {
                    status: 200,
                    body,
                    stored_body: Some(kept.to_string()),
                    keep: false,
                })
            })
        })
        .await
        .map_err(describe)?;
    failpoints::hit(Point::AfterCommitBeforeResponse);
    let (body, replayed) = match run {
        Run::Fresh(reply) => (Some(reply.body), false),
        Run::Replayed(replayed) => (replayed.body, true),
    };
    let Some(body) = body else {
        return Ok(Done {
            summary: "This call was already applied; the original result is too large to replay"
                .into(),
            data: json!({ "replayed": true, "note": "original response too large to replay" }),
            replayed: true,
        });
    };
    let stored: Value =
        serde_json::from_str(&body).map_err(|_| "internal error; try again".to_string())?;
    Ok(Done {
        summary: stored["summary"].as_str().unwrap_or_default().to_string(),
        data: stored["data"].clone(),
        replayed,
    })
}

pub(super) fn error_result(message: &str) -> Value {
    json!({ "content": [text_block(message)], "isError": true })
}

fn truncated(text: &str, max: usize) -> Option<String> {
    (text.chars().count() > max).then(|| text.chars().take(max).collect())
}

/// Shortens `field` of a JSON object and marks it with `<field>_truncated`.
fn shorten(value: &mut Value, field: &str, max: usize) {
    if let Some(map) = value.as_object_mut() {
        let cut = map
            .get(field)
            .and_then(Value::as_str)
            .and_then(|text| truncated(text, max));
        if let Some(cut) = cut {
            map.insert(field.to_string(), Value::String(cut));
            map.insert(format!("{field}_truncated"), Value::Bool(true));
        }
    }
}

fn plain(segments: &[Segment]) -> String {
    segments.iter().map(|s| s.text.as_str()).collect()
}

fn page_args(args: &mut Args) -> Result<(Option<i64>, Option<i64>), String> {
    Ok((args.opt_i64("limit")?, args.opt_i64("offset")?))
}

// ---- dispatch ----

/// Every project a restricted agent addresses must be on its list. Tools name
/// a project only through `project` and `issue` (`KEY-n`); the arguments that
/// point at other issues (`parent`, `to`, ...) must name the same project, which
/// the tools check themselves.
fn guard(access: &Access, arguments: &Value) -> Result<(), String> {
    if access.is_open() {
        return Ok(());
    }
    let named = |field: &str| arguments.get(field).and_then(Value::as_str);
    let from_issue = named("issue").and_then(|text| text.trim().rsplit_once('-').map(|p| p.0));
    for key in named("project").into_iter().chain(from_issue) {
        access
            .check_project(key)
            .map_err(|err| err.message().to_string())?;
    }
    Ok(())
}

const PLANNING_TOOLS: [&str; 4] = [
    "create_issue",
    "update_issue",
    "link_issues",
    "unlink_issues",
];

async fn plan_tool(
    store: &Store,
    p: Principal,
    plan: Option<i64>,
    name: &str,
    args: Args,
    key: Option<RequestKey>,
) -> Outcome {
    match name {
        "create_issue" => create_issue(store, p, args, key, plan).await,
        "update_issue" => update_issue(store, p, args, key, plan).await,
        "link_issues" => link_issues(store, p, args, key, plan).await,
        "unlink_issues" => unlink_issues(store, p, args, key, plan).await,
        _ => Err(format!("tool {name} is not implemented")),
    }
}

/// What the planning chat of `run` may change, read in the transaction of the
/// change. `None` for a call that is not limited to a chat's card.
fn planning_in(
    tx: &Transaction<'_>,
    run: Option<i64>,
) -> Result<Option<planning::Planning>, StoreError> {
    run.map(|run| {
        planning::of_run(tx, run)?
            .ok_or_else(|| Rejection::Forbidden("this run no longer plans in a chat".into()).into())
    })
    .transpose()
}

/// Runs a tool. `None` means there is no such tool (a protocol error).
pub async fn call(
    store: &Store,
    checks: &Checks,
    policy: &UrlPolicy,
    principal: &Principal,
    access: &Access,
    name: &str,
    mut arguments: Value,
) -> Option<Value> {
    let spec = specs().iter().find(|s| s.name == name)?;
    // The run of a planning chat, the one case in which a read-only key changes
    // something: the planning tools, inside its card.
    let mut planning = None;
    if !spec.read_only && !principal.scope.allows_writes() {
        if PLANNING_TOOLS.contains(&name)
            && let Some(run) = attach::current_run_id()
        {
            match store.read(move |c| planning::of_run(c, run)).await {
                Ok(found) => planning = found.map(|_| run),
                Err(err) => return Some(error_result(&describe(err))),
            }
        }
        if planning.is_none() {
            return Some(error_result(&format!(
                "this key is read-only, so {name} is not available; use a key with write scope"
            )));
        }
    }
    if let Err(message) = guard(access, &arguments) {
        return Some(error_result(&message));
    }
    // Read tools do not list `request_id`, so passing one is an unknown argument.
    let key = if spec.read_only {
        None
    } else {
        match take_request_key(principal, name, &mut arguments) {
            Ok(key) => key,
            Err(message) => return Some(error_result(&message)),
        }
    };
    let outcome = match Args::new(arguments) {
        Ok(args)
            if name.ends_with("webhook")
                || name.ends_with("webhooks")
                || name.ends_with("webhook_deliveries") =>
        {
            run_webhook(store, policy, *principal, name, args, key).await
        }
        Ok(args) if planning.is_some() => {
            plan_tool(store, *principal, planning, name, args, key).await
        }
        Ok(args) => run(store, checks, *principal, access, name, args, key).await,
        Err(message) => Err(message),
    };
    Some(render(outcome))
}

async fn run(
    store: &Store,
    checks: &Checks,
    p: Principal,
    access: &Access,
    name: &str,
    args: Args,
    key: Option<RequestKey>,
) -> Outcome {
    match name {
        "list_projects" => list_projects(store, access, args).await,
        "list_agents" => list_agents(store, p, access, args).await,
        "list_teams" => list_teams(store, access, args).await,
        "get_team" => get_team(store, access, args).await,
        "get_brief" => get_brief(store, args).await,
        "save_team" => save_team(store, p, access, args, key).await,
        "get_usage" => get_usage(store, access, args).await,
        "list_runs" => list_runs(store, p, access, args).await,
        "get_run" => get_run(store, p, access, args).await,
        "update_plan" => update_plan(args),
        "list_automations" => list_automations(store, args).await,
        "get_automation" => get_automation(store, args).await,
        "create_automation" => create_automation(store, p, args, key).await,
        "update_automation" => update_automation(store, p, args, key).await,
        "enable_automation" => set_automation_enabled(store, p, args, key, true).await,
        "disable_automation" => set_automation_enabled(store, p, args, key, false).await,
        "delete_automation" => delete_automation(store, p, args, key).await,
        "list_automation_firings" => list_automation_firings(store, args).await,
        "list_workflows" => list_workflows(store, p, args).await,
        "list_workflow_activity" => list_workflow_activity(store, p, args).await,
        "get_workflow" => get_workflow(store, p, args).await,
        "validate_workflow" => validate_workflow(store, p, args).await,
        "create_workflow" => create_workflow(store, p, args, key).await,
        "export_workflow_template" => export_workflow_template(store, p, args).await,
        "import_workflow_template" => import_workflow_template(store, p, args, key).await,
        "update_workflow" => update_workflow(store, p, args, key).await,
        "enable_workflow" => set_workflow_enabled(store, p, args, key, true).await,
        "disable_workflow" => set_workflow_enabled(store, p, args, key, false).await,
        "pause_workflow" => pause_workflow(store, p, args, key).await,
        "resume_workflow" => resume_workflow(store, p, args, key).await,
        "delete_workflow" => delete_workflow(store, p, args, key).await,
        "get_context_rules" => get_context_rules(store, p, args).await,
        "set_context_rules" => set_context_rules(store, p, args, key).await,
        "list_contexts" => list_contexts(store, p, args).await,
        "create_context" => create_context(store, p, args, key).await,
        "update_context" => update_context(store, p, args, key).await,
        "reset_context" => context_change(store, p, args, key, true).await,
        "archive_context" => context_change(store, p, args, key, false).await,
        "approve_context_instructions" => approve_context_instructions(store, p, args, key).await,
        "get_project" => get_project(store, args).await,
        "list_issues" => list_issues(store, args).await,
        "get_issue" => get_issue(store, args).await,
        "create_issue" => create_issue(store, p, args, key, None).await,
        "create_follow_up" => create_follow_up(store, p, args, key).await,
        "update_issue" => update_issue(store, p, args, key, None).await,
        "move_issue" => move_issue(store, checks, p, args, key).await,
        "triage_issue" => triage_issue(store, p, args, key).await,
        "review_removal" => review_removal(store, p, args, key).await,
        "archive_issue" => set_archived(store, p, args, key, true).await,
        "unarchive_issue" => set_archived(store, p, args, key, false).await,
        "add_comment" => add_comment(store, p, args, key).await,
        "list_comments" => list_comments(store, args).await,
        "list_artifacts" => list_artifacts(store, args).await,
        "get_artifact" => get_artifact(store, args).await,
        "get_artifact_review" => get_artifact_review(store, args).await,
        "attach_artifact" => attach::attach_artifact(store, p, args, key).await,
        "list_test_definitions" => list_test_definitions(store, args).await,
        "get_test_definition" => get_test_definition(store, args).await,
        "get_validation_policy" => get_validation_policy(store, args).await,
        "edit_comment" => edit_comment(store, p, args, key).await,
        "delete_comment" => delete_comment(store, p, args, key).await,
        "link_issues" => link_issues(store, p, args, key, None).await,
        "unlink_issues" => unlink_issues(store, p, args, key, None).await,
        "get_issue_areas" => get_issue_areas(store, args).await,
        "get_change" => get_change(store, args).await,
        "integrate_change" => integrate_change(store, p, args, key).await,
        "list_reviews" => list_reviews(store, args).await,
        "get_review" => get_review(store, args).await,
        "open_review" => open_review(store, p, args, key).await,
        "request_reviewer" => request_reviewer(store, p, args, key).await,
        "decide_review" => decide_review(store, p, args, key).await,
        "list_review_comments" => list_review_comments(store, args).await,
        "add_review_comment" => add_review_comment(store, p, args, key).await,
        "edit_review_comment" => edit_review_comment(store, p, args, key).await,
        "resolve_review_thread" => resolve_review_thread(store, p, args, key).await,
        "get_change_files" => get_change_files(store, args).await,
        "get_change_diff" => get_change_diff(store, args).await,
        "get_blocks" => get_blocks(store, access, args).await,
        "get_inbox" => get_inbox(store, p, access, args).await,
        "set_issue_areas" => set_issue_areas(store, p, args, key).await,
        "set_card_cycle" => set_card_cycle(store, p, args, key).await,
        "get_area_map" => get_area_map(store, args).await,
        "list_project_contexts" => list_project_contexts(store, args).await,
        "save_project_context" => save_project_context(store, p, args, key).await,
        "set_project_context_agent" => set_project_context_agent(store, p, args, key).await,
        "get_coordinator_notes" => get_coordinator_notes(store, args).await,
        "pin_coordinator_notes" => pin_coordinator_notes(store, p, args, key).await,
        "unpin_coordinator_notes" => unpin_coordinator_notes(store, p, args, key).await,
        "search" => search_tool(store, access, args).await,
        "list_documents" => list_documents(store, args).await,
        "get_document" => get_document(store, args).await,
        "create_document" => create_document(store, p, args, key).await,
        "update_document" => update_document(store, p, args, key).await,
        "list_cycles" => list_cycles(store, args).await,
        "get_cycle" => get_cycle(store, args).await,
        "check_cycle" => check_cycle(store, args).await,
        "list_initiatives" => list_initiatives(store, args).await,
        "get_initiative" => get_initiative(store, args).await,
        "create_initiative"
        | "update_initiative"
        | "add_initiative_requirement"
        | "update_initiative_requirement"
        | "move_initiative_requirement"
        | "remove_initiative_requirement"
        | "link_initiatives"
        | "unlink_initiatives" => change_initiative(store, p, name, args, key).await,
        "get_current_user" => get_current_user(store, p, args).await,
        "list_ideas" => list_ideas(store, args).await,
        "get_idea" => get_idea(store, args).await,
        "list_idea_approvers" => list_idea_approvers(store, args).await,
        "create_idea"
        | "update_idea"
        | "move_idea"
        | "add_idea_requirement"
        | "update_idea_requirement"
        | "remove_idea_requirement"
        | "link_ideas"
        | "unlink_ideas"
        | "attach_idea_document"
        | "detach_idea_document"
        | "ask_idea_questions"
        | "record_idea_discovery"
        | "propose_idea_breakdown"
        | "accept_idea_proposal"
        | "refuse_idea_proposal"
        | "evaluate_idea"
        | "confirm_idea_evaluation"
        | "decide_idea_open_tasks"
        | "set_idea_approver" => change_idea(store, p, name, args, key).await,
        "get_idea_proposal" => get_idea_proposal(store, args).await,
        "get_idea_discovery" => get_idea_discovery(store, args).await,
        "get_idea_evaluation" => get_idea_evaluation(store, args).await,
        _ => Err(format!("tool {name} is not implemented")),
    }
}

// ---- teams ----

fn take_team(args: &mut Args) -> Result<Option<TeamNamed>, String> {
    match args.take("team") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value)
            .map(Some)
            .map_err(|_| expected("team", "a user id or a name")),
    }
}

async fn list_teams(store: &Store, access: &Access, args: Args) -> Outcome {
    args.finish()?;
    let list: Vec<_> = store
        .read(aurora_store::teams::list)
        .await
        .map_err(describe)?
        .into_iter()
        .map(|t| teams::scoped(t, access))
        .collect();
    let names: Vec<&str> = list.iter().map(|t| t.name.as_str()).collect();
    done(
        format!("{} team(s): {}", list.len(), names.join(", ")),
        json!({ "teams": js(&list) }),
    )
}

async fn get_team(store: &Store, access: &Access, mut args: Args) -> Outcome {
    let team = take_team(&mut args)?.ok_or("argument `team` is required")?;
    args.finish()?;
    let found = store
        .read(move |c| aurora_store::teams::get(c, aurora_store::teams::find(c, &team)?))
        .await
        .map_err(describe)?;
    let found = teams::scoped(found, access);
    done(format!("Team {}", found.name), js(&found))
}

async fn get_brief(store: &Store, mut args: Args) -> Outcome {
    let target = take_issue(&mut args)?;
    args.finish()?;
    let (key, number) = (target.key, target.number);
    let identifier = format!("{key}-{number}");
    let url = store.public_url();
    let text = store
        .read(move |c| {
            aurora_store::prompt::brief::brief(c, now_millis(), &key, number, url.as_deref())
        })
        .await
        .map_err(describe)?;
    done(
        format!("Brief of {identifier}"),
        json!({ "issue": identifier, "brief": text }),
    )
}

async fn save_team(
    store: &Store,
    p: Principal,
    access: &Access,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let team = take_team(&mut args)?;
    let access = access.clone();
    write_tool(store, request, move |tx| {
        let saved = teams::save(tx, now_millis(), &p, team.as_ref(), args.map)?;
        let saved = teams::scoped(saved, &access);
        Ok(made(format!("Saved team {}", saved.name), js(&saved)))
    })
    .await
}

// ---- projects ----

async fn list_agents(store: &Store, p: Principal, access: &Access, args: Args) -> Outcome {
    args.finish()?;
    let mut list = store
        .read(move |c| agents::list_agents(c, &p))
        .await
        .map_err(describe)?;
    for agent in &mut list {
        // Even the owner's key gets no command line over MCP: model output
        // would carry it into a transcript.
        agent.private = None;
        if let Some(allowed) = access.allowed() {
            agent.projects.retain(|key| allowed.contains(key));
        }
    }
    let names: Vec<String> = list
        .iter()
        .map(|a| format!("{}{}", a.name, if a.enabled { "" } else { " (disabled)" }))
        .collect();
    done(
        format!("{} agent(s): {}", list.len(), names.join(", ")),
        json!({ "agents": list.iter().map(js).collect::<Vec<_>>() }),
    )
}

async fn get_usage(store: &Store, access: &Access, mut args: Args) -> Outcome {
    let from = args.opt_str("from")?;
    let to = args.opt_str("to")?;
    args.finish()?;
    let allowed = access.allowed().map(<[String]>::to_vec);
    let report = store
        .read(move |c| {
            runs::usage_report(
                c,
                from.as_deref().filter(|s| !s.is_empty()),
                to.as_deref().filter(|s| !s.is_empty()),
                allowed.as_deref(),
            )
        })
        .await
        .map_err(describe)?;
    done(
        format!(
            "{} run(s) from {} to {}: {} limit hit(s)",
            report.total.runs, report.from, report.to, report.total.limit_hits
        ),
        js(&report),
    )
}

/// A run as the API shows it to the same caller.
fn run_view(p: Principal, run: &runs::Run) -> Value {
    if p.role == Role::Agent {
        crate::runs::agent_view(run)
    } else {
        js(run)
    }
}

fn run_line(run: &runs::Run) -> String {
    format!(
        "run {} of {}: {}",
        run.id,
        run.issue,
        run.outcome.map_or(run.status.as_str(), RunOutcome::as_str)
    )
}

async fn list_runs(store: &Store, p: Principal, access: &Access, mut args: Args) -> Outcome {
    let issue = match args.opt_str("issue")? {
        Some(text) => Some(
            text.trim()
                .rsplit_once('-')
                .and_then(|(key, n)| Some((key.to_string(), n.parse::<i64>().ok()?)))
                .ok_or("issue must look like KEY-12")?,
        ),
        None => None,
    };
    let project = args.opt_str("project")?;
    let outcome = match args.opt_str("outcome")? {
        Some(text) => Some(RunOutcome::parse(&text).ok_or_else(|| {
            format!(
                "outcome must be one of {}",
                RunOutcome::ALL.map(RunOutcome::as_str).join(", ")
            )
        })?),
        None => None,
    };
    let (limit, offset) = page_args(&mut args)?;
    args.finish()?;
    let mut allowed = access.allowed().map(<[String]>::to_vec);
    if let Some(project) = project {
        // `guard` has already refused a project the caller may not name.
        allowed = Some(vec![project]);
    }
    let filter = runs::RunFilter {
        issue,
        outcome,
        allowed_projects: allowed,
        limit,
        offset,
        ..runs::RunFilter::default()
    };
    let list = store
        .read(move |c| runs::list_runs(c, &filter))
        .await
        .map_err(describe)?;
    let lines: Vec<String> = list.iter().map(run_line).collect();
    done(
        format!("{} run(s): {}", list.len(), lines.join("; ")),
        json!({ "runs": list.iter().map(|run| run_view(p, run)).collect::<Vec<_>>() }),
    )
}

async fn get_run(store: &Store, p: Principal, access: &Access, mut args: Args) -> Outcome {
    let id = args.req_i64("id")?;
    args.finish()?;
    let run = store
        .read(move |c| runs::get_run(c, id))
        .await
        .map_err(describe)?
        .run;
    access
        .check_project(&run.project)
        .map_err(|err| err.message().to_string())?;
    done(run_line(&run), run_view(p, &run))
}

/// Checks the plan and answers; it stores nothing. The runner reads the call
/// from the agent's output and keeps the plan on the run that made it.
fn update_plan(mut args: Args) -> Outcome {
    let plan = args.take("plan").ok_or("argument `plan` is required")?;
    args.finish()?;
    let steps = plan.as_array().ok_or_else(|| expected("plan", "a list"))?;
    if steps.len() > runs::MAX_PLAN_STEPS {
        return Err(format!("a plan has at most {} steps", runs::MAX_PLAN_STEPS));
    }
    let mut done_steps = 0;
    for (i, step) in steps.iter().enumerate() {
        let text = step.get("step").and_then(Value::as_str).unwrap_or("");
        if text.trim().is_empty() {
            return Err(format!("step {} needs `step`, a few words", i + 1));
        }
        match step.get("status").and_then(Value::as_str) {
            Some("completed") => done_steps += 1,
            Some("pending" | "in_progress") => {}
            _ => {
                return Err(format!(
                    "step {} needs `status`: pending, in_progress or completed",
                    i + 1
                ));
            }
        }
    }
    done(
        format!("Plan saved: {done_steps} of {} steps done", steps.len()),
        json!({ "steps": steps.len(), "completed": done_steps }),
    )
}

async fn list_projects(store: &Store, access: &Access, args: Args) -> Outcome {
    args.finish()?;
    let mut list = store
        .read(projects::list_projects)
        .await
        .map_err(describe)?;
    list.retain(|project| access.allows(&project.key));
    let names: Vec<String> = list
        .iter()
        .map(|p| format!("{} ({})", p.key, p.name))
        .collect();
    done(
        format!("{} project(s): {}", list.len(), names.join(", ")),
        json!({ "projects": list.iter().map(js).collect::<Vec<_>>() }),
    )
}

fn compact_initiative(view: &initiatives::InitiativeView) -> Value {
    let mut value = js(view);
    shorten(&mut value, "description", LIST_DESCRIPTION_CHARS);
    value
}

async fn get_project(store: &Store, mut args: Args) -> Outcome {
    let key = args.req_str("project")?;
    args.finish()?;
    let found = store
        .read(move |c| {
            let project = projects::get_project(c, &key)?;
            Ok((
                project,
                projects::list_columns(c, &key)?,
                projects::list_issue_types(c, &key)?,
                projects::list_labels(c, &key)?,
                initiatives::list_initiatives(c, now_millis(), &key, None)?,
            ))
        })
        .await
        .map_err(describe)?;
    let (project, columns, types, labels, initiatives) = found;
    done(
        format!(
            "{} ({}): {} column(s), {} issue type(s), {} label(s), {} initiative(s)",
            project.key,
            project.name,
            columns.len(),
            types.len(),
            labels.len(),
            initiatives.len()
        ),
        json!({
            "project": project,
            "columns": columns,
            "issue_types": types,
            "labels": labels,
            "initiatives": initiatives.iter().map(compact_initiative).collect::<Vec<_>>(),
        }),
    )
}

async fn list_cycles(store: &Store, mut args: Args) -> Outcome {
    let key = args.req_str("project")?;
    let state = args
        .opt_str("state")?
        .map(|text| {
            CycleState::parse(&text)
                .ok_or_else(|| format!("unknown state {text}; use planned, open, paused or closed"))
        })
        .transpose()?;
    args.finish()?;
    let list = store
        .read(move |c| cycles::list_cycles(c, &key, state))
        .await
        .map_err(describe)?;
    done(
        format!("{} cycle(s)", list.len()),
        json!({ "cycles": list }),
    )
}

async fn get_cycle(store: &Store, mut args: Args) -> Outcome {
    let key = args.req_str("project")?;
    let id = args.req_i64("id")?;
    args.finish()?;
    let cycle = store
        .read(move |c| cycles::get_cycle(c, &key, id))
        .await
        .map_err(describe)?;
    done(
        format!("Cycle {id} [{}]: {}", cycle.state.as_str(), cycle.name),
        js(&cycle),
    )
}

async fn check_cycle(store: &Store, mut args: Args) -> Outcome {
    let key = args.req_str("project")?;
    let id = args.req_i64("id")?;
    args.finish()?;
    let check = store
        .read(move |c| cycle_check::check(c, &key, id))
        .await
        .map_err(describe)?;
    let summary = if check.ready {
        format!("Cycle {id} is ready to open")
    } else {
        format!("Cycle {id} cannot open: {}", check.text())
    };
    done(summary, js(&check))
}

async fn list_initiatives(store: &Store, mut args: Args) -> Outcome {
    let key = args.req_str("project")?;
    let status = args
        .opt_str("status")?
        .map(|text| {
            InitiativeStatus::parse(&text).ok_or_else(|| {
                format!(
                    "unknown status {text}; use proposed, planned, active, paused, completed or \
                     canceled"
                )
            })
        })
        .transpose()?;
    args.finish()?;
    let list = store
        .read(move |c| initiatives::list_initiatives(c, now_millis(), &key, status))
        .await
        .map_err(describe)?;
    done(
        format!("{} initiative(s)", list.len()),
        json!({ "initiatives": list.iter().map(compact_initiative).collect::<Vec<_>>() }),
    )
}

async fn get_initiative(store: &Store, mut args: Args) -> Outcome {
    let key = args.req_str("project")?;
    let id = args.req_i64("id")?;
    args.finish()?;
    let found = store
        .read(move |c| {
            let limit = Some(issues::MAX_LIMIT);
            initiatives::get_initiative(c, now_millis(), &key, id, limit, None)
        })
        .await
        .map_err(describe)?;
    done(
        format!(
            "Initiative {id} [{}] version {}: {}",
            found.view.initiative.status.as_str(),
            found.view.initiative.version,
            found.view.initiative.name
        ),
        js(&found),
    )
}

async fn change_initiative(
    store: &Store,
    p: Principal,
    name: &str,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let key = args.req_str("project")?;
    if name == "create_initiative" {
        let new: initiatives::NewInitiative = body_of(args)?;
        return write_tool(store, request, move |tx| {
            let view = initiatives::create_initiative(tx, now_millis(), &p, &key, new)?;
            let said = format!("Created initiative {}", view.initiative.id);
            Ok(made(said, js(&view)))
        })
        .await;
    }
    let id = args.req_i64("id")?;
    let said = format!("Changed initiative {id}");
    match name {
        "update_initiative" => {
            let patch: initiatives::InitiativePatch = body_of(args)?;
            write_tool(store, request, move |tx| {
                let now = now_millis();
                let view = initiatives::update_initiative(tx, now, &p, &key, id, patch)?;
                Ok(made(said, js(&view)))
            })
            .await
        }
        "add_initiative_requirement" => {
            let new: ideas::NewRequirement = body_of(args)?;
            write_tool(store, request, move |tx| {
                let now = now_millis();
                let added = initiative_content::add_requirement(tx, now, &p, &key, id, new)?;
                Ok(made(said, js(&added)))
            })
            .await
        }
        "update_initiative_requirement" => {
            let requirement = args.req_i64("requirement_id")?;
            let patch: ideas::RequirementPatch = body_of(args)?;
            write_tool(store, request, move |tx| {
                let now = now_millis();
                let changed = initiative_content::update_requirement(
                    tx,
                    now,
                    &p,
                    &key,
                    id,
                    requirement,
                    patch,
                )?;
                Ok(made(said, js(&changed)))
            })
            .await
        }
        "move_initiative_requirement" => {
            let requirement = args.req_i64("requirement_id")?;
            let up = match args.req_str("direction")?.as_str() {
                "up" => true,
                "down" => false,
                _ => return Err(expected("direction", "up or down")),
            };
            args.finish()?;
            write_tool(store, request, move |tx| {
                let now = now_millis();
                let ordered =
                    initiative_content::move_requirement(tx, now, &p, &key, id, requirement, up)?;
                Ok(made(said, js(&ordered)))
            })
            .await
        }
        "remove_initiative_requirement" => {
            let requirement = args.req_i64("requirement_id")?;
            args.finish()?;
            write_tool(store, request, move |tx| {
                let now = now_millis();
                initiative_content::remove_requirement(tx, now, &p, &key, id, requirement)?;
                Ok(made(said, json!({ "removed": requirement })))
            })
            .await
        }
        "link_initiatives" => {
            let kind = args.req_str("kind")?;
            let kind = ideas::LinkKind::parse(&kind).ok_or_else(|| {
                expected("kind", "depends_on, part_of, conflicts_with or refines")
            })?;
            let to = args.req_i64("to")?;
            args.finish()?;
            write_tool(store, request, move |tx| {
                let now = now_millis();
                let link = initiative_content::add_link(tx, now, &p, &key, id, kind, to)?;
                Ok(made(said, js(&link)))
            })
            .await
        }
        "unlink_initiatives" => {
            let link = args.req_i64("link_id")?;
            args.finish()?;
            write_tool(store, request, move |tx| {
                initiative_content::remove_link(tx, now_millis(), &p, &key, id, link)?;
                Ok(made(said, json!({ "removed": link })))
            })
            .await
        }
        other => Err(format!("unknown tool {other}")),
    }
}

async fn get_current_user(store: &Store, p: Principal, args: Args) -> Outcome {
    args.finish()?;
    let user = store
        .read(move |c| auth::get_user(c, p.user_id))
        .await
        .map_err(describe)?;
    done(
        format!(
            "{} (user {}, {}), key scope {}",
            user.name,
            user.id,
            user.role.as_str(),
            p.scope.as_str()
        ),
        json!({ "user": user, "scope": p.scope.as_str(), "role": p.role.as_str() }),
    )
}

// ---- issues ----

async fn list_issues(store: &Store, mut args: Args) -> Outcome {
    let key = args.req_str("project")?;
    let column_id = args.opt_i64("column_id")?;
    let column = args.opt_str("column")?;
    let state = args
        .opt_str("state_type")?
        .map(|t| parse_state(&t))
        .transpose()?;
    let label_id = args.opt_i64("label_id")?;
    let label = args.opt_str("label")?;
    let assignee_id = args.opt_i64("assignee_id")?;
    let context_id = args.opt_i64("context_id")?;
    let parent = match args.take("parent") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text == "none" => Some(ParentFilter::None),
        Some(value) => Some(ParentFilter::Number(
            issue_number_in(&key, value)
                .map_err(|e| format!("argument `parent`: {e} (or the text none)"))?,
        )),
    };
    let include_archived = args.opt_bool("include_archived")?.unwrap_or(false);
    let archived_only = args.opt_bool("archived_only")?.unwrap_or(false);
    let (limit, offset) = page_args(&mut args)?;
    args.finish()?;
    if column_id.is_some() && column.is_some() {
        return Err("give only one of column_id and column".into());
    }
    if label_id.is_some() && label.is_some() {
        return Err("give only one of label_id and label".into());
    }
    let limit = limit.unwrap_or(DEFAULT_ISSUE_PAGE).clamp(1, MAX_ISSUE_PAGE);
    let found = store
        .read(move |c| {
            let column_id = match (column_id, column) {
                (Some(id), _) => Some(id),
                (None, Some(name)) => Some(resolve_column(c, &key, ColumnSel::Name(name))?),
                (None, None) => None,
            };
            let label_id = match (label_id, label) {
                (Some(id), _) => Some(id),
                (None, Some(name)) => resolve_labels(c, &key, vec![Named::Name(name)])?.pop(),
                (None, None) => None,
            };
            let filter = IssueFilter {
                column_id,
                state_type: state,
                label_id,
                assignee_id,
                context_id,
                parent,
                include_archived,
                archived_only,
                limit: Some(limit),
                offset,
            };
            let list = issues::list_issues(c, &key, &filter)?;
            Ok((list, projects::list_columns(c, &key)?))
        })
        .await
        .map_err(describe)?;
    let (list, columns) = found;
    let lines: Vec<String> = list
        .issues
        .iter()
        .map(|i| {
            let column = columns.iter().find(|c| c.id == i.column_id);
            format!(
                "{} [{}] {}",
                i.identifier,
                column.map_or("?", |c| c.name.as_str()),
                i.title
            )
        })
        .collect();
    let next = list.offset + i64::try_from(list.issues.len()).unwrap_or(0);
    let mut data = json!({
        "issues": list.issues.iter().map(|i| {
            let mut v = js(i);
            shorten(&mut v, "description", LIST_DESCRIPTION_CHARS);
            v
        }).collect::<Vec<_>>(),
        "total": list.total,
        "limit": list.limit,
        "offset": list.offset,
    });
    if next < list.total {
        data["next_offset"] = json!(next);
    }
    done(
        format!(
            "{} of {} issue(s) from offset {}:\n{}",
            list.issues.len(),
            list.total,
            list.offset,
            lines.join("\n")
        ),
        data,
    )
}

async fn get_issue(store: &Store, mut args: Args) -> Outcome {
    let target = take_issue(&mut args)?;
    args.finish()?;
    let (key, number) = (target.key, target.number);
    let found = store
        .read(move |c| {
            let detail = issues::get_issue(c, &key, number)?;
            let comments = comments::list_comments(c, &key, number)?;
            let count: usize = comments.iter().map(|top| 1 + top.replies.len()).sum();
            let columns = projects::list_columns(c, &key)?;
            let labels = projects::list_labels(c, &key)?;
            let validation = aurora_store::validation_gate::for_issue(c, &key, number)?;
            Ok((detail, count, columns, labels, validation))
        })
        .await
        .map_err(describe)?;
    let (detail, count, columns, labels, validation) = found;
    let column = columns.iter().find(|c| c.id == detail.issue.column_id);
    let label_names: Vec<&str> = labels
        .iter()
        .filter(|l| detail.issue.labels.contains(&l.id))
        .map(|l| l.name.as_str())
        .collect();
    let summary = format!(
        "{} {:?} in {} ({}){}; {} comment(s), {} child(ren); validation {}",
        detail.issue.identifier,
        detail.issue.title,
        column.map_or("?", |c| c.name.as_str()),
        column.map_or("?", |c| c.state_type.as_str()),
        if detail.issue.blocked {
            ", blocked"
        } else {
            ""
        },
        count,
        detail.children.len(),
        validation.state.as_str()
    );
    let mut data = js(&detail);
    data["validation"] = js(&validation);
    data["comments_count"] = json!(count);
    data["label_names"] = json!(label_names);
    data["column"] = column.map_or(Value::Null, js);
    done(summary, data)
}

fn issue_made(verb: &str, detail: &issues::IssueDetail) -> Done {
    let mut summary = format!(
        "{verb} {} {:?}",
        detail.issue.identifier, detail.issue.title
    );
    if let Some(why) = &detail.no_run {
        summary.push_str(&format!("; {why}"));
    }
    made(summary, js(detail))
}

fn parse_priority(key: &str, value: Value) -> Result<aurora_store::issues::Priority, String> {
    let text = as_string(key, value)?;
    issues::Priority::parse(&text)
        .ok_or_else(|| format!("unknown priority {text}; use urgent, high, medium or low"))
}

async fn create_issue(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
    plan: Option<i64>,
) -> Outcome {
    let key = args.req_str("project")?;
    let title = args.req_str("title")?;
    let description = args.opt_str("description")?;
    let type_id = args.opt_i64("type_id")?;
    let type_name = args.opt_str("type")?;
    let column = take_column(&mut args)?;
    let assignee_id = args.opt_i64("assignee_id")?;
    let context_id = args.opt_i64("context_id")?;
    let assignee = args.opt_str("assignee")?;
    let parent = take_issue_number(&mut args, "parent", &key)?;
    let initiative = args.opt_i64("initiative")?;
    let priority = args.patch("priority", parse_priority)?.flatten();
    let labels = take_labels(&mut args)?;
    args.finish()?;
    if type_id.is_some() && type_name.is_some() {
        return Err("give only one of type_id and type".into());
    }
    if assignee_id.is_some() && assignee.is_some() {
        return Err("give only one of assignee_id and assignee".into());
    }
    write_tool(store, request, move |tx| {
        let type_id = match type_name {
            Some(name) => Some(resolve_type(tx, &key, &name)?),
            None => type_id,
        };
        let column_id = column
            .map(|sel| resolve_column(tx, &key, sel))
            .transpose()?;
        let assignee_id = match assignee {
            Some(name) => Some(resolve_user(tx, &name)?),
            None => assignee_id,
        };
        let labels = labels
            .map(|l| resolve_labels(tx, &key, l))
            .transpose()?
            .unwrap_or_default();
        let new = NewIssue {
            title,
            description,
            type_id,
            column_id,
            assignee_id,
            context_id,
            parent,
            initiative,
            priority,
            labels,
        };
        let detail = match planning_in(tx, plan)? {
            Some(plan) => plan.create(tx, now_millis(), &key, new)?,
            None => issues::create_issue(tx, now_millis(), &p, &key, new)?,
        };
        Ok(issue_made("Created", &detail))
    })
    .await
}

async fn create_follow_up(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let target = take_issue(&mut args)?;
    let (key, number) = (target.key, target.number);
    // The rest are the fields of the REST body.
    let body: aurora_store::follow_up::FollowUp = serde_json::from_value(Value::Object(args.map))
        .map_err(|e| format!("bad arguments: {e}"))?;
    write_tool(store, request, move |tx| {
        let done = aurora_store::follow_up::create(tx, now_millis(), &p, &key, number, body)?;
        let verb = if done.created {
            "Created"
        } else {
            "Already asked for"
        };
        Ok(made(
            format!(
                "{verb} {} {:?}; {key}-{number} waits on it",
                done.issue.issue.identifier, done.issue.issue.title
            ),
            js(&done),
        ))
    })
    .await
}

async fn triage_issue(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let target = take_issue(&mut args)?;
    let (key, number) = (target.key, target.number);
    // The rest are the fields of the REST body.
    let body: aurora_store::triage::Triage = serde_json::from_value(Value::Object(args.map))
        .map_err(|e| format!("bad arguments: {e}"))?;
    write_tool(store, request, move |tx| {
        let detail = aurora_store::triage::apply(tx, now_millis(), &p, &key, number, body)?;
        Ok(issue_made("Triaged", &detail))
    })
    .await
}

async fn review_removal(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let target = take_issue(&mut args)?;
    let (key, number) = (target.key, target.number);
    // `cannot_assess` stands alone; otherwise the arguments are the fields of
    // the REST body's `review`.
    let unassessed = args.map.contains_key("cannot_assess");
    let body = if unassessed && args.map.len() == 1 {
        let reason = args.map.remove("cannot_assess");
        json!({ "cannot_assess": { "reason": reason } })
    } else {
        json!({ "review": Value::Object(args.map) })
    };
    let step: aurora_store::removal::Step =
        serde_json::from_value(body).map_err(|e| format!("bad arguments: {e}"))?;
    write_tool(store, request, move |tx| {
        let done = aurora_store::removal::apply(tx, now_millis(), &p, &key, number, step)?;
        let count = done.options.len();
        let said = if unassessed {
            format!("Returned the removal request of {key}-{number} to people")
        } else {
            format!("Attached {count} option(s) to {key}-{number}")
        };
        Ok(made(said, js(&done)))
    })
    .await
}

async fn update_issue(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
    plan: Option<i64>,
) -> Outcome {
    let target = take_issue(&mut args)?;
    let (key, number) = (target.key, target.number);
    let title = args.opt_str("title")?;
    let description = args.patch("description", as_string)?;
    let type_id = args.opt_i64("type_id")?;
    let type_name = args.opt_str("type")?;
    let assignee_id = args.patch("assignee_id", as_i64)?;
    let context_id = args.patch("context_id", as_i64)?;
    let assignee = args.patch("assignee", as_string)?;
    let parent_key = key.clone();
    let parent = args.patch("parent", |_, v| issue_number_in(&parent_key, v))?;
    let initiative = args.patch("initiative", as_i64)?;
    let priority = args.patch("priority", parse_priority)?;
    let labels = take_labels(&mut args)?;
    let marks = MarkPatch {
        links_reviewed: args.opt_bool("links_reviewed")?,
        standalone_reason: args.patch("standalone_reason", as_string)?,
        open_question: args.patch("open_question", as_string)?,
        triaging: args.opt_bool("triaging")?,
    };
    args.finish()?;
    if type_id.is_some() && type_name.is_some() {
        return Err("give only one of type_id and type".into());
    }
    if assignee_id.is_some() && assignee.is_some() {
        return Err("give only one of assignee_id and assignee".into());
    }
    let nothing = marks.is_empty()
        && title.is_none()
        && description.is_none()
        && type_id.is_none()
        && type_name.is_none()
        && assignee_id.is_none()
        && assignee.is_none()
        && context_id.is_none()
        && parent.is_none()
        && initiative.is_none()
        && priority.is_none()
        && labels.is_none();
    if nothing {
        return Err(
            "nothing to change: pass at least one of title, description, type, assignee, parent, initiative, priority, labels, links_reviewed, standalone_reason, open_question, triaging"
                .into(),
        );
    }
    write_tool(store, request, move |tx| {
        let type_id = match type_name {
            Some(name) => Some(resolve_type(tx, &key, &name)?),
            None => type_id,
        };
        let assignee_id = match assignee {
            Some(Some(name)) => Some(Some(resolve_user(tx, &name)?)),
            Some(None) => Some(None),
            None => assignee_id,
        };
        let labels = labels.map(|l| resolve_labels(tx, &key, l)).transpose()?;
        let patch = IssuePatch {
            title,
            description,
            type_id,
            assignee_id,
            context_id,
            parent,
            initiative,
            priority,
            labels,
        };
        let p = match planning_in(tx, plan)? {
            Some(plan) => {
                if !marks.is_empty() {
                    return Err(Rejection::Forbidden(
                        "a planning chat sets no readiness marks".into(),
                    )
                    .into());
                }
                plan.check_update(tx, &key, number, &patch)?;
                plan.actor()
            }
            None => p,
        };
        let mut detail = issues::update_issue(tx, now_millis(), &p, &key, number, patch)?;
        if !marks.is_empty() {
            detail = intake::mark(tx, now_millis(), &p, &key, number, marks)?;
        }
        Ok(issue_made("Updated", &detail))
    })
    .await
}

async fn move_issue(
    store: &Store,
    checks: &Checks,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let target = take_issue(&mut args)?;
    let (key, number) = (target.key, target.number);
    let column =
        take_column(&mut args)?.ok_or("name the target with column_id, column or state_type")?;
    let before = take_issue_number(&mut args, "before", &key)?;
    let after = take_issue_number(&mut args, "after", &key)?;
    let note = args.opt_str("note")?;
    let skip_reason = args.opt_str("skip_reason")?;
    args.finish()?;
    if before.is_some() && after.is_some() {
        return Err("give only one of before and after".into());
    }
    let column_id = {
        let key = key.clone();
        store
            .read(move |conn| resolve_column(conn, &key, column))
            .await
            .map_err(describe)?
    };
    let card = completion::Card {
        project: key,
        number,
        target: MoveTarget {
            column_id,
            before,
            after,
            position: None,
            skip_reason,
        },
        note,
    };
    // The same body a `write_tool` records, so a replay reads it the same way.
    let render = |detail: &issues::IssueDetail| {
        // The removal gate leaves a card it holds where it was.
        let verb = if detail.removal.is_some() {
            "Removal request open, check the column of"
        } else {
            "Moved"
        };
        let done = issue_made(verb, detail);
        Ok(json!({ "summary": done.summary, "data": done.data }).to_string())
    };
    let run = completion::move_issue(store, checks, p, card, request, render)
        .await
        .map_err(describe)?;
    failpoints::hit(Point::AfterCommitBeforeResponse);
    let (reply_status, body, replayed) = match run {
        Run::Fresh(reply) => (reply.status, Some(reply.body), false),
        Run::Replayed(replayed) => (replayed.status, replayed.body, true),
    };
    let Some(body) = body else {
        return Ok(Done {
            summary: "This call was already applied; the original result is too large to replay"
                .into(),
            data: json!({ "replayed": true, "note": "original response too large to replay" }),
            replayed: true,
        });
    };
    let stored: Value =
        serde_json::from_str(&body).map_err(|_| "internal error; try again".to_string())?;
    if reply_status != 200 {
        return Err(format!(
            "{}. Details: {}",
            stored["error"].as_str().unwrap_or("completion refused"),
            stored["refusal"]
        ));
    }
    Ok(Done {
        summary: stored["summary"].as_str().unwrap_or_default().to_string(),
        data: stored["data"].clone(),
        replayed,
    })
}

async fn set_archived(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
    archive: bool,
) -> Outcome {
    let target = take_issue(&mut args)?;
    args.finish()?;
    let (key, number) = (target.key, target.number);
    write_tool(store, request, move |tx| {
        let detail = if archive {
            issues::archive_issue(tx, now_millis(), &p, &key, number)?
        } else {
            issues::unarchive_issue(tx, now_millis(), &p, &key, number)?
        };
        let verb = match (archive, detail.issue.archived) {
            (true, true) => "Archived",
            (true, false) => "Removal requested, not archived:",
            (false, _) => "Unarchived",
        };
        Ok(issue_made(verb, &detail))
    })
    .await
}

// ---- comments ----

async fn add_comment(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let target = take_issue(&mut args)?;
    let body = args.req_str("body")?;
    let parent = args.opt_i64("parent")?;
    args.finish()?;
    let (key, number) = (target.key, target.number);
    write_tool(store, request, move |tx| {
        let comment = comments::add_comment(
            tx,
            now_millis(),
            &p,
            &key,
            number,
            NewComment { body, parent },
        )?;
        let mentions: Vec<&str> = comment.mentions.iter().map(|m| m.name.as_str()).collect();
        Ok(made(
            format!(
                "Added comment {} on {}{}{}",
                comment.id,
                comment.issue.identifier,
                if mentions.is_empty() {
                    String::new()
                } else {
                    format!(", mentioning {}", mentions.join(", "))
                },
                comment
                    .notices
                    .iter()
                    .map(|notice| format!("; {notice}"))
                    .collect::<String>()
            ),
            js(&comment),
        ))
    })
    .await
}

fn shrink_comment(value: &mut Value) {
    shorten(value, "body", LIST_COMMENT_CHARS);
    if let Some(replies) = value.get_mut("replies").and_then(Value::as_array_mut) {
        for reply in replies {
            shrink_comment(reply);
        }
    }
}

async fn list_comments(store: &Store, mut args: Args) -> Outcome {
    let target = take_issue(&mut args)?;
    let (limit, offset) = page_args(&mut args)?;
    args.finish()?;
    let limit = usize::try_from(limit.unwrap_or(DEFAULT_COMMENT_PAGE as i64))
        .unwrap_or(DEFAULT_COMMENT_PAGE)
        .clamp(1, MAX_COMMENT_PAGE);
    let offset = usize::try_from(offset.unwrap_or(0)).map_err(|_| "offset must not be negative")?;
    let (key, number) = (target.key, target.number);
    let all = store
        .read(move |c| comments::list_comments(c, &key, number))
        .await
        .map_err(describe)?;
    let total = all.len();
    let page: Vec<Value> = all
        .iter()
        .skip(offset)
        .take(limit)
        .map(|c| {
            let mut v = js(c);
            shrink_comment(&mut v);
            v
        })
        .collect();
    let mut data = json!({ "comments": page, "total": total, "limit": limit, "offset": offset });
    if offset + page.len() < total {
        data["next_offset"] = json!(offset + page.len());
    }
    done(
        format!(
            "{} of {total} top-level comment(s) from offset {offset}",
            page.len()
        ),
        data,
    )
}

async fn list_artifacts(store: &Store, mut args: Args) -> Outcome {
    let target = take_issue(&mut args)?;
    args.finish()?;
    let (key, number) = (target.key, target.number);
    let found = store
        .read(move |c| artifacts::list_artifacts(c, &key, number))
        .await
        .map_err(describe)?;
    done(
        format!("{} artifact(s)", found.len()),
        json!({ "artifacts": found }),
    )
}

async fn list_test_definitions(store: &Store, mut args: Args) -> Outcome {
    let key = args.req_str("project")?;
    args.finish()?;
    let found = store
        .read(move |c| test_definitions::list(c, &key))
        .await
        .map_err(describe)?;
    done(
        format!("{} test definition(s)", found.len()),
        json!({ "test_definitions": found }),
    )
}

async fn get_test_definition(store: &Store, mut args: Args) -> Outcome {
    let key = args.req_str("project")?;
    let name = args.req_str("name")?;
    args.finish()?;
    let found = store
        .read(move |c| test_definitions::get_by_name(c, &key, &name))
        .await
        .map_err(describe)?;
    done(
        format!("test definition {}", found.name),
        json!({ "test_definition": found }),
    )
}

async fn get_validation_policy(store: &Store, mut args: Args) -> Outcome {
    let target = take_issue(&mut args)?;
    args.finish()?;
    let (key, number) = (target.key, target.number);
    let text = format!("validation policy of {key}-{number}");
    let found = store
        .read(move |c| validation_policy::task_policy(c, &key, number))
        .await
        .map_err(describe)?;
    done(text, json!({ "validation_policy": found }))
}

async fn get_artifact(store: &Store, mut args: Args) -> Outcome {
    let key = take_project_or_issue(&mut args)?;
    let id = args.req_i64("artifact_id")?;
    args.finish()?;
    let project = key.clone();
    let found = store
        .read(move |c| artifacts::get_artifact(c, &project, id))
        .await
        .map_err(describe)?;
    let download = format!("/api/v1/projects/{key}/artifacts/{id}/revisions/{{number}}/content");
    let mut data = js(&found);
    data["download"] = json!(download);
    done(
        format!(
            "{} on {}: {} revision(s)",
            found.name, found.issue.identifier, found.revision_count
        ),
        data,
    )
}

async fn get_artifact_review(store: &Store, mut args: Args) -> Outcome {
    let key = take_project_or_issue(&mut args)?;
    let id = args.req_i64("artifact_id")?;
    let number = args.req_i64("revision")?;
    args.finish()?;
    let found = store
        .read(move |c| {
            let (_, revision) = artifacts::get_revision(c, &key, id, number)?;
            let decisions = artifact_review::decisions(c, revision.id)?;
            Ok((revision.review_state, decisions))
        })
        .await
        .map_err(describe)?;
    done(
        format!("revision {number}: {}", found.0.as_str()),
        json!({ "revision": number, "state": found.0, "decisions": found.1 }),
    )
}

async fn edit_comment(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let key = take_project_or_issue(&mut args)?;
    let id = args.req_i64("comment_id")?;
    let body = args.req_str("body")?;
    args.finish()?;
    write_tool(store, request, move |tx| {
        let comment = comments::edit_comment(tx, now_millis(), &p, &key, id, &body)?;
        Ok(made(
            format!(
                "Edited comment {} on {}",
                comment.id, comment.issue.identifier
            ),
            js(&comment),
        ))
    })
    .await
}

async fn delete_comment(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let key = take_project_or_issue(&mut args)?;
    let id = args.req_i64("comment_id")?;
    args.finish()?;
    write_tool(store, request, move |tx| {
        comments::delete_comment(tx, now_millis(), &p, &key, id)?;
        Ok(made(
            format!("Deleted comment {id}"),
            json!({ "deleted": id }),
        ))
    })
    .await
}

// ---- links ----

async fn link_issues(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
    plan: Option<i64>,
) -> Outcome {
    let target = take_issue(&mut args)?;
    let (key, number) = (target.key, target.number);
    let to = args.take("to").ok_or("argument `to` is required")?;
    let to = issue_number_in(&key, to).map_err(|e| format!("argument `to`: {e}"))?;
    let kind = args.req_str("kind")?;
    args.finish()?;
    let (kind, blocked_by) = match kind.as_str() {
        "blocks" => (LinkKind::Blocks, false),
        "blocked_by" => (LinkKind::Blocks, true),
        "relates" => (LinkKind::Relates, false),
        "duplicates" => (LinkKind::Duplicates, false),
        other => {
            return Err(format!(
                "unknown kind {other}; use blocks, blocked_by, relates or duplicates"
            ));
        }
    };
    write_tool(store, request, move |tx| {
        let now = now_millis();
        let p = match planning_in(tx, plan)? {
            Some(plan) => {
                plan.check_link(tx, &key, number, to)?;
                plan.actor()
            }
            None => p,
        };
        let link = if blocked_by {
            links::add_blocker(tx, now, &p, &key, number, to)?
        } else {
            links::add_link(tx, now, &p, &key, number, to, kind)?
        };
        Ok(made(
            format!(
                "Linked: {} {} {} (link {})",
                link.from.identifier,
                link.kind.as_str(),
                link.to.identifier,
                link.id
            ),
            json!({ "link": link }),
        ))
    })
    .await
}

fn areas_outcome(check: &aurora_store::areas::IssueAreaCheck) -> (String, Value) {
    (
        format!(
            "{} area(s); the latest run's files: {:?}",
            check.effective.len(),
            check.state
        ),
        json!({ "areas": check }),
    )
}

async fn get_issue_areas(store: &Store, mut args: Args) -> Outcome {
    let target = take_issue(&mut args)?;
    args.finish()?;
    let (key, number) = (target.key, target.number);
    let check = store
        .read(move |c| aurora_store::areas::check_issue(c, &key, number))
        .await
        .map_err(describe)?;
    let (text, data) = areas_outcome(&check);
    Ok(made(text, data))
}

async fn get_change(store: &Store, mut args: Args) -> Outcome {
    let target = take_issue(&mut args)?;
    args.finish()?;
    let (key, number) = (target.key, target.number);
    let label = format!("{key}-{number}");
    let view = store
        .read(move |c| crate::routes::change_view(c, &key, number))
        .await
        .map_err(describe)?;
    let change = &view["change"];
    let summary = if change.is_null() {
        format!("{label} has no change")
    } else {
        format!(
            "{label}: {} change {} with {} revision(s)",
            change["state"].as_str().unwrap_or_default(),
            change["identifier"].as_str().unwrap_or_default(),
            change["revisions"].as_array().map_or(0, Vec::len)
        )
    };
    done(summary, view)
}

/// The body a replay reads back: `{summary, data}` like every write tool,
/// with the status the API would answer (`409` blocked, `503` failed).
fn integration_tool_reply(answer: &crate::gitwork::integrate::Answer) -> Result<Reply, StoreError> {
    use crate::gitwork::integrate::Answer;
    use aurora_store::integration::AttemptState;
    let api = crate::routes::integration_reply(answer)?;
    let (summary, data) = match answer {
        Answer::Blocked(blocks) => (
            format!(
                "Not integrated: {}",
                blocks
                    .iter()
                    .map(|b| b.block.reason.as_str())
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
            json!({ "blocks": blocks }),
        ),
        Answer::Recorded(attempt) => {
            let summary = match attempt.state {
                AttemptState::Integrated => format!(
                    "Integrated into {} at {}",
                    attempt.target,
                    attempt.result.as_deref().unwrap_or_default()
                ),
                AttemptState::Conflict => format!(
                    "Not integrated: {} file(s) conflict with {}: {}",
                    attempt.files.len(),
                    attempt.target,
                    attempt.files.join(", ")
                ),
                AttemptState::Failed | AttemptState::Pending => format!(
                    "Not integrated: {}",
                    attempt
                        .message
                        .as_deref()
                        .unwrap_or("the integration failed")
                ),
            };
            (summary, json!({ "integration": attempt }))
        }
    };
    Ok(Reply {
        body: json!({ "summary": summary, "data": data }).to_string(),
        ..api
    })
}

async fn integrate_change(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let target = take_issue(&mut args)?;
    args.finish()?;
    let request = request
        .ok_or("integrate_change needs a request_id, so that a repeat never integrates twice")?;
    let run = crate::gitwork::integrate::integrate_logged(
        store,
        &crate::gitwork::Git::system(),
        p,
        &target.key,
        target.number,
        request,
        integration_tool_reply,
    )
    .await
    .map_err(describe)?;
    failpoints::hit(Point::AfterCommitBeforeResponse);
    let (status, body, replayed) = match run {
        Run::Fresh(reply) => (reply.status, Some(reply.body), false),
        Run::Replayed(replayed) => (replayed.status, replayed.body, true),
    };
    let stored: Value = body
        .and_then(|body| serde_json::from_str(&body).ok())
        .ok_or("internal error; try again")?;
    let summary = stored["summary"].as_str().unwrap_or_default().to_string();
    if status != 200 {
        return Err(summary);
    }
    Ok(Done {
        summary,
        data: stored["data"].clone(),
        replayed,
    })
}

fn review_summary(review: &aurora_store::reviews::Review) -> String {
    format!(
        "review {} of revision {}: {}, {} reviewer(s), {} person and {} agent approval(s){}",
        review.id,
        review.revision,
        review.state.as_str(),
        review.reviewers.len(),
        review.person_approvals,
        review.agent_approvals,
        if review.current { "" } else { " (not current)" }
    )
}

async fn list_reviews(store: &Store, mut args: Args) -> Outcome {
    let target = take_issue(&mut args)?;
    args.finish()?;
    let (key, number) = (target.key, target.number);
    let label = format!("{key}-{number}");
    let reviews = store
        .read(move |c| aurora_store::reviews::for_issue(c, &key, number))
        .await
        .map_err(describe)?;
    let summary = match reviews.last() {
        None => format!("{label} has no review"),
        Some(newest) => format!(
            "{label}: {} review(s); newest {}",
            reviews.len(),
            review_summary(newest)
        ),
    };
    done(summary, json!({ "reviews": reviews }))
}

async fn get_review(store: &Store, mut args: Args) -> Outcome {
    let target = take_issue(&mut args)?;
    let review = args.req_i64("review")?;
    args.finish()?;
    let (key, number) = (target.key, target.number);
    let review = store
        .read(move |c| aurora_store::reviews::get(c, &key, number, review))
        .await
        .map_err(describe)?;
    done(review_summary(&review), json!({ "review": review }))
}

async fn open_review(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let target = take_issue(&mut args)?;
    let revision = args.opt_str("revision")?;
    args.finish()?;
    let (key, number) = (target.key, target.number);
    write_tool(store, request, move |tx| {
        let review =
            aurora_store::reviews::open(tx, now_millis(), &p, &key, number, revision.as_deref())?;
        Ok(made(
            format!("Opened {}", review_summary(&review)),
            json!({ "review": review }),
        ))
    })
    .await
}

async fn request_reviewer(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let target = take_issue(&mut args)?;
    let review = args.req_i64("review")?;
    let user = args.req_i64("user_id")?;
    args.finish()?;
    let (key, number) = (target.key, target.number);
    write_tool(store, request, move |tx| {
        let review = aurora_store::reviews::request_reviewer(
            tx,
            now_millis(),
            &p,
            &key,
            number,
            review,
            user,
        )?;
        Ok(made(
            format!("Reviewer {user} asked; {}", review_summary(&review)),
            json!({ "review": review }),
        ))
    })
    .await
}

async fn decide_review(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    use aurora_store::reviews::Verdict;
    let target = take_issue(&mut args)?;
    let review = args.req_i64("review")?;
    let decision = args.req_str("decision")?;
    let verdict = Verdict::parse(&decision)
        .ok_or_else(|| expected("decision", "approve, request_changes or reject"))?;
    let note = args.opt_str("note")?;
    args.finish()?;
    let (key, number) = (target.key, target.number);
    write_tool(store, request, move |tx| {
        let (review, decision_id) = aurora_store::reviews::decide(
            tx,
            now_millis(),
            &p,
            &key,
            number,
            review,
            verdict,
            note.as_deref(),
        )?;
        Ok(made(
            format!(
                "Recorded {} (decision {decision_id}); {}",
                verdict.as_str(),
                review_summary(&review)
            ),
            json!({ "review": review, "decision_id": decision_id }),
        ))
    })
    .await
}

fn thread_summary(thread: &aurora_store::review_comments::Thread) -> String {
    let place = match &thread.anchor {
        Some(a) => format!("{} line {} ({})", a.path, a.line, a.side.as_str()),
        None => "the review".to_string(),
    };
    format!(
        "thread {} on {place}: {} repl(ies), {}",
        thread.comment.id,
        thread.comment.replies.len(),
        if thread.resolved.is_some() {
            "resolved"
        } else {
            "open"
        }
    )
}

async fn list_review_comments(store: &Store, mut args: Args) -> Outcome {
    let target = take_issue(&mut args)?;
    let review = args.req_i64("review")?;
    args.finish()?;
    let (key, number) = (target.key, target.number);
    let threads = store
        .read(move |c| aurora_store::review_comments::threads(c, &key, number, review))
        .await
        .map_err(describe)?;
    let open = aurora_store::review_comments::open_count(&threads);
    done(
        format!("review {review}: {} thread(s), {open} open", threads.len()),
        json!({ "threads": threads, "open": open }),
    )
}

async fn add_review_comment(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    use aurora_store::review_comments::{NewReviewComment, Side};
    let target = take_issue(&mut args)?;
    let review = args.req_i64("review")?;
    let body = args.req_str("body")?;
    let parent = args.opt_i64("parent")?;
    let path = args.opt_str("path")?;
    let side = match args.opt_str("side")? {
        None => None,
        Some(text) => Some(Side::parse(&text).ok_or_else(|| expected("side", "old or new"))?),
    };
    let line = args.opt_i64("line")?;
    args.finish()?;
    let (key, number) = (target.key, target.number);
    write_tool(store, request, move |tx| {
        let thread = aurora_store::review_comments::add(
            tx,
            now_millis(),
            &p,
            &key,
            number,
            review,
            NewReviewComment {
                body,
                parent,
                path,
                side,
                line,
            },
        )?;
        Ok(made(
            format!("Commented; {}", thread_summary(&thread)),
            json!({ "thread": thread }),
        ))
    })
    .await
}

async fn edit_review_comment(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let target = take_issue(&mut args)?;
    let review = args.req_i64("review")?;
    let comment = args.req_i64("comment")?;
    let body = args.req_str("body")?;
    args.finish()?;
    let (key, number) = (target.key, target.number);
    write_tool(store, request, move |tx| {
        let thread = aurora_store::review_comments::edit(
            tx,
            now_millis(),
            &p,
            &key,
            number,
            review,
            comment,
            &body,
        )?;
        Ok(made(
            format!("Edited comment {comment}; {}", thread_summary(&thread)),
            json!({ "thread": thread }),
        ))
    })
    .await
}

async fn resolve_review_thread(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let target = take_issue(&mut args)?;
    let review = args.req_i64("review")?;
    let comment = args.req_i64("comment")?;
    let resolved = args
        .opt_bool("resolved")?
        .ok_or_else(|| expected("resolved", "true or false"))?;
    args.finish()?;
    let (key, number) = (target.key, target.number);
    write_tool(store, request, move |tx| {
        let thread = aurora_store::review_comments::set_resolved(
            tx,
            now_millis(),
            &p,
            &key,
            number,
            review,
            comment,
            resolved,
        )?;
        Ok(made(thread_summary(&thread), json!({ "thread": thread })))
    })
    .await
}

fn diff_summary(diff: &crate::gitwork::diff::ChangeDiff) -> String {
    format!(
        "{} file(s), +{} \u{2212}{}{}",
        diff.files.len(),
        diff.added,
        diff.removed,
        if diff.truncated {
            ", some content left out for size"
        } else {
            ""
        }
    )
}

async fn get_change_files(store: &Store, mut args: Args) -> Outcome {
    let target = take_issue(&mut args)?;
    let revision = args.opt_str("revision")?;
    args.finish()?;
    let loaded = crate::gitwork::diff::load(store, &target.key, target.number)
        .await
        .map_err(describe)?;
    let files = loaded
        .files(revision.as_deref())
        .await
        .map_err(|err| err.message())?;
    let label = format!("{}-{}", target.key, target.number);
    done(
        format!("{label} revision {}: {}", files.to, diff_summary(&files)),
        json!({ "files": files }),
    )
}

async fn get_change_diff(store: &Store, mut args: Args) -> Outcome {
    let target = take_issue(&mut args)?;
    let from = args.opt_str("from")?;
    let to = args.opt_str("to")?;
    args.finish()?;
    let loaded = crate::gitwork::diff::load(store, &target.key, target.number)
        .await
        .map_err(describe)?;
    let diff = loaded
        .between(from.as_deref(), to.as_deref())
        .await
        .map_err(|err| err.message())?;
    let label = format!("{}-{}", target.key, target.number);
    done(
        format!(
            "{label} {}..{}: {}",
            diff.from_label,
            diff.to,
            diff_summary(&diff)
        ),
        json!({ "diff": diff }),
    )
}

async fn get_blocks(store: &Store, access: &Access, mut args: Args) -> Outcome {
    let run = args.opt_i64("run")?;
    let list = match run {
        Some(id) => {
            args.finish()?;
            let list = store
                .read(move |c| aurora_store::why_blocked::for_run(c, id))
                .await
                .map_err(describe)?;
            access
                .check_project(&list.project)
                .map_err(|err| err.message().to_string())?;
            list
        }
        None => {
            let target = take_issue(&mut args)?;
            args.finish()?;
            let (key, number) = (target.key, target.number);
            store
                .read(move |c| aurora_store::why_blocked::for_issue(c, &key, number))
                .await
                .map_err(describe)?
        }
    };
    let what = match list.run_id {
        Some(id) => format!("run {id} of {}", list.issue),
        None => list.issue.clone(),
    };
    let summary = if list.blocks.is_empty() {
        format!("Nothing blocks {what}")
    } else {
        let reasons: Vec<&str> = list
            .blocks
            .iter()
            .map(|b| b.block.reason.as_str())
            .collect();
        format!(
            "{} block(s) on {what}: {}",
            list.blocks.len(),
            reasons.join("; ")
        )
    };
    let data = serde_json::to_value(&list).map_err(|err| err.to_string())?;
    done(summary, data)
}

async fn get_inbox(store: &Store, p: Principal, access: &Access, mut args: Args) -> Outcome {
    let filter = crate::inbox::Filter {
        project: args.opt_str("project")?,
        kind: args.opt_str("kind")?,
    };
    args.finish()?;
    let inbox = crate::inbox::read(store, access, p.user_id, filter)
        .await
        .map_err(|err| err.message().to_string())?;
    let lines: Vec<String> = inbox
        .items
        .iter()
        .map(|t| format!("{}: {}", t.ranked.item.label, t.ranked.item.reason))
        .collect();
    let summary = if lines.is_empty() {
        format!(
            "Nothing waits for a person ({} put aside)",
            inbox.deferred.len()
        )
    } else {
        format!(
            "{} item(s) wait, {} put aside: {}",
            inbox.items.len(),
            inbox.deferred.len(),
            lines.join("; ")
        )
    };
    let data = serde_json::to_value(&inbox).map_err(|err| err.to_string())?;
    done(summary, data)
}

fn area_map_outcome(map: &[aurora_store::areas::NamedArea]) -> Done {
    made(
        format!("{} named area(s)", map.len()),
        json!({ "areas": map }),
    )
}

async fn get_area_map(store: &Store, mut args: Args) -> Outcome {
    let key = args.req_str("project")?;
    args.finish()?;
    let map = store
        .read(move |c| aurora_store::areas::map_of_project(c, &key))
        .await
        .map_err(describe)?;
    Ok(area_map_outcome(&map))
}

async fn list_project_contexts(store: &Store, mut args: Args) -> Outcome {
    let project = args.req_str("project")?;
    args.finish()?;
    let contexts = store
        .read(move |c| aurora_store::project_contexts::list(c, &project))
        .await
        .map_err(describe)?;
    done(
        format!("{} project context(s)", contexts.len()),
        json!({"contexts": contexts}),
    )
}

async fn save_project_context(
    store: &Store,
    actor: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let project = args.req_str("project")?;
    let id = args.opt_i64("context_id")?;
    let input = aurora_store::project_contexts::ContextInput {
        name: args.req_str("name")?,
        owns: args.opt_str("owns")?,
        instructions: args.opt_str("instructions")?,
        archived: args.opt_bool("archived")?.unwrap_or(false),
        paths: match args.take("paths") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                serde_json::from_value(value)
                    .map_err(|_| expected("paths", "an array of strings"))?,
            ),
        },
        limit_paths: args.opt_bool("limit_paths")?,
    };
    args.finish()?;
    write_tool(store, request, move |tx| {
        let context =
            aurora_store::project_contexts::save(tx, now_millis(), &actor, &project, id, input)?;
        Ok(made(
            format!("Saved context {}", context.name),
            json!(context),
        ))
    })
    .await
}

async fn set_project_context_agent(
    store: &Store,
    actor: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let project = args.req_str("project")?;
    let context = args.req_i64("context_id")?;
    let agent = args.req_i64("agent_id")?;
    let input = aurora_store::project_contexts::LinkInput {
        model: args.opt_str("model")?,
        effort: args.opt_str("effort")?,
        unlink: args.opt_bool("unlink")?.unwrap_or(false),
    };
    args.finish()?;
    write_tool(store, request, move |tx| {
        aurora_store::project_contexts::set_link(
            tx,
            now_millis(),
            &actor,
            &project,
            context,
            agent,
            input,
        )?;
        Ok(made(
            "Saved agent link",
            json!({"context_id": context, "agent_id": agent}),
        ))
    })
    .await
}

fn notes_outcome(info: &aurora_store::notes::NotesInfo) -> Done {
    let text = match &info.pinned {
        Some(pinned) => format!(
            "coordinator notes: document {} \"{}\" ({} characters)",
            pinned.document_id, pinned.title, pinned.chars
        ),
        None => "no coordinator notes pinned".to_string(),
    };
    made(text, json!({ "notes": info }))
}

async fn get_coordinator_notes(store: &Store, mut args: Args) -> Outcome {
    let key = args.req_str("project")?;
    args.finish()?;
    let info = store
        .read(move |c| aurora_store::notes::info(c, &key))
        .await
        .map_err(describe)?;
    Ok(notes_outcome(&info))
}

async fn pin_coordinator_notes(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let key = args.req_str("project")?;
    let document = args.req_i64("document")?;
    args.finish()?;
    write_tool(store, request, move |tx| {
        let info = aurora_store::notes::pin(tx, now_millis(), &p, &key, document)?;
        Ok(notes_outcome(&info))
    })
    .await
}

async fn unpin_coordinator_notes(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let key = args.req_str("project")?;
    args.finish()?;
    write_tool(store, request, move |tx| {
        let info = aurora_store::notes::unpin(tx, now_millis(), &p, &key)?;
        Ok(notes_outcome(&info))
    })
    .await
}

async fn set_issue_areas(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let target = take_issue(&mut args)?;
    let (key, number) = (target.key, target.number);
    let bad = || expected("areas", "an array of strings");
    let areas: Vec<String> = match args.take("areas") {
        Some(Value::Array(list)) => list
            .into_iter()
            .map(|item| item.as_str().map(str::to_string).ok_or_else(bad))
            .collect::<Result<_, _>>()?,
        _ => return Err(bad()),
    };
    args.finish()?;
    write_tool(store, request, move |tx| {
        aurora_store::areas::set_areas(tx, now_millis(), &p, &key, number, &areas)?;
        let check = aurora_store::areas::check_issue(tx, &key, number)?;
        let (text, data) = areas_outcome(&check);
        Ok(made(text, data))
    })
    .await
}

async fn set_card_cycle(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let target = take_issue(&mut args)?;
    let (key, number) = (target.key, target.number);
    let bad = || expected("cycle", "a cycle id or null");
    let cycle = match args.take("cycle") {
        Some(Value::Null) => None,
        Some(value) => Some(value.as_i64().ok_or_else(bad)?),
        None => return Err(bad()),
    };
    args.finish()?;
    write_tool(store, request, move |tx| {
        let card = cycles::set_card_cycle(tx, now_millis(), &p, &key, number, cycle)?;
        let summary = match card.issue.cycle_id {
            Some(id) => format!("{} is in cycle {id}", card.issue.identifier),
            None => format!("{} is in no cycle", card.issue.identifier),
        };
        Ok(made(
            summary,
            json!({ "issue": card.issue.identifier, "cycle_id": card.issue.cycle_id }),
        ))
    })
    .await
}

async fn unlink_issues(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
    plan: Option<i64>,
) -> Outcome {
    let key = take_project_or_issue(&mut args)?;
    let id = args.req_i64("link_id")?;
    args.finish()?;
    write_tool(store, request, move |tx| {
        let p = match planning_in(tx, plan)? {
            Some(plan) => {
                plan.check_unlink(tx, &key, id)?;
                plan.actor()
            }
            None => p,
        };
        links::remove_link(tx, now_millis(), &p, &key, id)?;
        Ok(made(format!("Removed link {id}"), json!({ "removed": id })))
    })
    .await
}

// ---- ideas ----

async fn list_ideas(store: &Store, mut args: Args) -> Outcome {
    let key = args.req_str("project")?;
    args.finish()?;
    let (list, links) = store
        .read(move |c| Ok((ideas::list_ideas(c, &key)?, ideas::list_links(c, &key)?)))
        .await
        .map_err(describe)?;
    let lines: Vec<String> = list
        .iter()
        .map(|i| format!("{} [{}] {}", i.number, i.stage.as_str(), i.title))
        .collect();
    // Texts are left to get_idea.
    let brief: Vec<Value> = list
        .iter()
        .map(|i| {
            json!({
                "number": i.number,
                "title": i.title,
                "stage": i.stage,
                "version": i.version,
                "approved_version": i.approved_version,
            })
        })
        .collect();
    done(
        format!("{} idea(s):\n{}", list.len(), lines.join("\n")),
        json!({ "ideas": brief, "links": js(&links) }),
    )
}

async fn get_idea(store: &Store, mut args: Args) -> Outcome {
    let key = args.req_str("project")?;
    let number = args.req_i64("number")?;
    args.finish()?;
    let idea = store
        .read(move |c| ideas::get_idea(c, &key, number))
        .await
        .map_err(describe)?;
    done(
        format!(
            "Idea {number} [{}] version {}: {}",
            idea.idea.stage.as_str(),
            idea.idea.version,
            idea.idea.title
        ),
        js(&idea),
    )
}

async fn list_idea_approvers(store: &Store, mut args: Args) -> Outcome {
    let key = args.req_str("project")?;
    args.finish()?;
    let list = store
        .read(move |c| ideas::list_approvers(c, &key))
        .await
        .map_err(describe)?;
    done(
        format!("{} approver(s) besides the owner", list.len()),
        json!({ "approvers": js(&list) }),
    )
}

async fn get_idea_proposal(store: &Store, mut args: Args) -> Outcome {
    let key = args.req_str("project")?;
    let number = planned_number(store, &mut args, &key).await?;
    args.finish()?;
    let planned = store
        .read(move |c| crate::ideas::planned(c, &key, number))
        .await
        .map_err(describe)?;
    done(format!("Planning of idea {number}"), js(&planned))
}

async fn get_idea_discovery(store: &Store, mut args: Args) -> Outcome {
    let key = args.req_str("project")?;
    let number = planned_number(store, &mut args, &key).await?;
    args.finish()?;
    let list = store
        .read(move |c| idea_discovery::list(c, &key, number))
        .await
        .map_err(describe)?;
    done(
        format!("{} discovery report(s) of idea {number}", list.len()),
        json!({ "reports": js(&list) }),
    )
}

fn status_word(status: EvaluationStatus) -> &'static str {
    match status {
        EvaluationStatus::Proposed => "proposed, waiting for a person to confirm it",
        EvaluationStatus::Confirmed => "confirmed",
    }
}

async fn get_idea_evaluation(store: &Store, mut args: Args) -> Outcome {
    let key = args.req_str("project")?;
    let number = args.req_i64("number")?;
    args.finish()?;
    let list = store
        .read(move |c| idea_evaluation::list(c, &key, number))
        .await
        .map_err(describe)?;
    done(
        format!("{} evaluation note(s) of idea {number}", list.len()),
        json!({ "evaluations": js(&list) }),
    )
}

/// The remaining arguments as the body of the matching REST call.
fn body_of<T: serde::de::DeserializeOwned>(args: Args) -> Result<T, String> {
    serde_json::from_value(Value::Object(args.map)).map_err(|e| format!("bad arguments: {e}"))
}

async fn change_idea(
    store: &Store,
    p: Principal,
    name: &str,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let key = args.req_str("project")?;
    if name == "create_idea" {
        let new: ideas::NewIdea = body_of(args)?;
        return write_tool(store, request, move |tx| {
            let idea = ideas::create_idea(tx, now_millis(), &p, &key, new)?;
            let said = format!("Created idea {}", idea.idea.number);
            Ok(made(said, js(&idea)))
        })
        .await;
    }
    if name == "set_idea_approver" {
        let user = args.req_i64("user_id")?;
        let allowed = args
            .opt_bool("approver")?
            .ok_or("argument `approver` is required")?;
        args.finish()?;
        return write_tool(store, request, move |tx| {
            let list = ideas::set_approver(tx, now_millis(), &p, &key, user, allowed)?;
            Ok(made(
                format!("{} approver(s) besides the owner", list.len()),
                json!({ "approvers": js(&list) }),
            ))
        })
        .await;
    }
    let planning = matches!(
        name,
        "ask_idea_questions"
            | "record_idea_discovery"
            | "propose_idea_breakdown"
            | "accept_idea_proposal"
            | "refuse_idea_proposal"
    );
    let number = if planning {
        planned_number(store, &mut args, &key).await?
    } else {
        args.req_i64("number")?
    };
    let said = format!("Changed idea {number}");
    match name {
        "ask_idea_questions" => {
            let body: crate::ideas::QuestionsBody = body_of(args)?;
            let run = workflow_limits::calling_run();
            write_tool(store, request, move |tx| {
                let (version, questions) = (body.version, &body.questions);
                let now = now_millis();
                let idea = idea_planner::ask(tx, now, &p, run, &key, number, version, questions)?;
                Ok(made(said, js(&idea)))
            })
            .await
        }
        "record_idea_discovery" => {
            let body: crate::ideas::DiscoveryBody = body_of(args)?;
            let run = workflow_limits::calling_run();
            write_tool(store, request, move |tx| {
                let (version, report) = body.split();
                let now = now_millis();
                let found =
                    idea_discovery::record(tx, now, &p, run, &key, number, version, report)?;
                let said = format!(
                    "Discovery report of idea {number}, version {}",
                    found.idea_version
                );
                Ok(made(said, js(&found)))
            })
            .await
        }
        "propose_idea_breakdown" => {
            let body: crate::ideas::ProposeBody = body_of(args)?;
            let run = workflow_limits::calling_run();
            write_tool(store, request, move |tx| {
                let (version, breakdown) = body.split();
                let now = now_millis();
                let proposal =
                    idea_planner::propose(tx, now, &p, run, &key, number, version, breakdown)?;
                let said = format!(
                    "Proposal {} of idea {number}: {} problem(s), {} possible duplicate(s)",
                    proposal.id,
                    proposal.problems.len(),
                    proposal.duplicates.len()
                );
                Ok(made(said, js(&proposal)))
            })
            .await
        }
        "evaluate_idea" => {
            let new: idea_evaluation::NewEvaluation = body_of(args)?;
            let run = workflow_limits::calling_run();
            write_tool(store, request, move |tx| {
                let written = idea_evaluation::write(tx, now_millis(), &p, run, &key, number, new)?;
                let said = format!(
                    "Evaluation {} of idea {number}, {}",
                    written.id,
                    status_word(written.status)
                );
                Ok(made(said, js(&written)))
            })
            .await
        }
        "confirm_idea_evaluation" => {
            let id = args.req_i64("evaluation_id")?;
            args.finish()?;
            write_tool(store, request, move |tx| {
                let confirmed = idea_evaluation::confirm(tx, now_millis(), &p, &key, number, id)?;
                Ok(made(
                    format!("Evaluation {id} of idea {number} confirmed"),
                    js(&confirmed),
                ))
            })
            .await
        }
        "accept_idea_proposal" => {
            let id = args.req_i64("proposal_id")?;
            args.finish()?;
            write_tool(store, request, move |tx| {
                let proposal = idea_delivery::accept(tx, now_millis(), &p, &key, number, id)?;
                Ok(made(said, js(&proposal)))
            })
            .await
        }
        "refuse_idea_proposal" => {
            let id = args.req_i64("proposal_id")?;
            let reason = args.req_str("reason")?;
            args.finish()?;
            write_tool(store, request, move |tx| {
                let now = now_millis();
                let proposal = idea_planning::refuse(tx, now, &p, &key, number, id, &reason)?;
                Ok(made(said, js(&proposal)))
            })
            .await
        }
        "decide_idea_open_tasks" => {
            let wanted: idea_replanning::OpenTasks = body_of(args)?;
            write_tool(store, request, move |tx| {
                let idea =
                    idea_replanning::decide_open_tasks(tx, now_millis(), &p, &key, number, wanted)?;
                Ok(made(said, js(&idea)))
            })
            .await
        }
        "update_idea" => {
            let patch: ideas::IdeaPatch = body_of(args)?;
            write_tool(store, request, move |tx| {
                let idea = ideas::update_idea(tx, now_millis(), &p, &key, number, patch)?;
                Ok(made(said, js(&idea)))
            })
            .await
        }
        "move_idea" => {
            let wanted: ideas::StageMove = body_of(args)?;
            write_tool(store, request, move |tx| {
                let idea = ideas::move_stage(tx, now_millis(), &p, &key, number, wanted)?;
                Ok(made(said, js(&idea)))
            })
            .await
        }
        "add_idea_requirement" => {
            let new: ideas::NewRequirement = body_of(args)?;
            write_tool(store, request, move |tx| {
                let added = ideas::add_requirement(tx, now_millis(), &p, &key, number, new)?;
                Ok(made(said, js(&added)))
            })
            .await
        }
        "update_idea_requirement" => {
            let id = args.req_i64("requirement_id")?;
            let patch: ideas::RequirementPatch = body_of(args)?;
            write_tool(store, request, move |tx| {
                let changed =
                    ideas::update_requirement(tx, now_millis(), &p, &key, number, id, patch)?;
                Ok(made(said, js(&changed)))
            })
            .await
        }
        "remove_idea_requirement" => {
            let id = args.req_i64("requirement_id")?;
            args.finish()?;
            write_tool(store, request, move |tx| {
                ideas::remove_requirement(tx, now_millis(), &p, &key, number, id)?;
                Ok(made(said, json!({ "removed": id })))
            })
            .await
        }
        "link_ideas" => {
            let kind = args.req_str("kind")?;
            let kind = ideas::LinkKind::parse(&kind).ok_or_else(|| {
                format!("unknown kind {kind:?}; use depends_on, part_of, conflicts_with or refines")
            })?;
            let to = args.req_i64("to")?;
            args.finish()?;
            write_tool(store, request, move |tx| {
                let link = ideas::add_link(tx, now_millis(), &p, &key, number, kind, to)?;
                Ok(made(said, js(&link)))
            })
            .await
        }
        "unlink_ideas" => {
            let id = args.req_i64("link_id")?;
            args.finish()?;
            write_tool(store, request, move |tx| {
                ideas::remove_link(tx, now_millis(), &p, &key, number, id)?;
                Ok(made(said, json!({ "removed": id })))
            })
            .await
        }
        "attach_idea_document" => {
            let id = args.req_i64("document_id")?;
            args.finish()?;
            write_tool(store, request, move |tx| {
                let idea = ideas::add_document(tx, now_millis(), &p, &key, number, id)?;
                Ok(made(said, js(&idea)))
            })
            .await
        }
        _ => {
            let id = args.req_i64("link_id")?;
            args.finish()?;
            write_tool(store, request, move |tx| {
                ideas::remove_document(tx, now_millis(), &p, &key, number, id)?;
                Ok(made(said, json!({ "removed": id })))
            })
            .await
        }
    }
}

// ---- search ----

async fn search_tool(store: &Store, access: &Access, mut args: Args) -> Outcome {
    let q = args.req_str("q")?;
    let project = args.opt_str("project")?;
    let kinds = match args.take("kinds") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            let mut kinds = Vec::new();
            for item in items {
                let text = as_string("kinds", item)?;
                kinds.push(Kind::parse(&text).ok_or_else(|| {
                    format!("unknown kind {text:?}; use issue, comment, document or idea")
                })?);
            }
            Some(kinds)
        }
        Some(_) => return Err(expected("kinds", "an array of kinds")),
    };
    let include_archived = args.opt_bool("include_archived")?.unwrap_or(false);
    let (limit, offset) = page_args(&mut args)?;
    args.finish()?;
    let limit = limit
        .unwrap_or(DEFAULT_SEARCH_PAGE)
        .clamp(1, MAX_SEARCH_PAGE);
    let query = SearchQuery {
        q: q.clone(),
        project,
        kinds,
        include_archived,
        limit: Some(limit),
        offset,
    };
    let allowed: Option<Vec<String>> = access.allowed().map(<[String]>::to_vec);
    let results = store
        .read(move |c| search::search_in(c, &query, allowed.as_deref()))
        .await
        .map_err(describe)?;
    let hits: Vec<Value> = results
        .hits
        .iter()
        .map(|h| {
            json!({
                "kind": h.kind.as_str(),
                "project": h.project,
                "issue": h.issue,
                "comment_id": h.comment_id,
                "document": h.document,
                "idea": h.idea,
                "title": plain(&h.title),
                "snippet": plain(&h.snippet),
                "archived": h.archived,
                "exact": h.exact,
            })
        })
        .collect();
    let lines: Vec<String> = results
        .hits
        .iter()
        .map(|h| {
            let what = match (&h.issue, &h.document) {
                (Some(i), _) => format!("{} {}", i.identifier, i.title),
                (None, Some(d)) => format!("document {} {}", d.id, d.title),
                _ => h.idea.as_ref().map_or_else(
                    || "?".to_string(),
                    |i| format!("idea {} {}", i.number, i.title),
                ),
            };
            format!("{}: {what}", h.kind.as_str())
        })
        .collect();
    let offset = offset.unwrap_or(0);
    done(
        format!(
            "{} of {}{} hit(s) for {q:?}:\n{}",
            hits.len(),
            results.total,
            if results.total_capped { "+" } else { "" },
            lines.join("\n")
        ),
        json!({
            "query": q,
            "total": results.total,
            "total_capped": results.total_capped,
            "limit": limit,
            "offset": offset,
            "hits": hits,
        }),
    )
}

// ---- documents ----

async fn list_documents(store: &Store, mut args: Args) -> Outcome {
    let key = args.req_str("project")?;
    let include_archived = args.opt_bool("include_archived")?.unwrap_or(false);
    let (limit, offset) = page_args(&mut args)?;
    args.finish()?;
    let limit = usize::try_from(limit.unwrap_or(DEFAULT_DOCUMENT_PAGE as i64))
        .unwrap_or(DEFAULT_DOCUMENT_PAGE)
        .clamp(1, MAX_DOCUMENT_PAGE);
    let offset = usize::try_from(offset.unwrap_or(0)).map_err(|_| "offset must not be negative")?;
    let list = store
        .read(move |c| documents::list_documents(c, &key, include_archived))
        .await
        .map_err(describe)?;
    let tree = documents::in_tree_order(list);
    let total = tree.len();
    let page: Vec<Value> = tree
        .iter()
        .skip(offset)
        .take(limit)
        .map(|(depth, d)| {
            let mut v = js(d);
            v["depth"] = json!(depth);
            v
        })
        .collect();
    let mut data = json!({ "documents": page, "total": total, "limit": limit, "offset": offset });
    if offset + page.len() < total {
        data["next_offset"] = json!(offset + page.len());
    }
    done(format!("{} of {total} document(s)", page.len()), data)
}

async fn get_document(store: &Store, mut args: Args) -> Outcome {
    let key = args.req_str("project")?;
    let id = args.req_i64("id")?;
    let max = args.opt_i64("max_body_chars")?;
    args.finish()?;
    let max = usize::try_from(max.unwrap_or(DEFAULT_BODY_CHARS as i64))
        .unwrap_or(DEFAULT_BODY_CHARS)
        .clamp(1, documents::MAX_BODY_CHARS);
    let detail = store
        .read(move |c| documents::get_document(c, &key, id))
        .await
        .map_err(describe)?;
    let mut data = js(&detail);
    data["body_chars"] = json!(detail.document.body.chars().count());
    shorten(&mut data, "body", max);
    done(
        format!(
            "Document {} {:?}, revision {}",
            detail.document.id, detail.document.title, detail.document.revision
        ),
        data,
    )
}

async fn create_document(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let key = args.req_str("project")?;
    let title = args.req_str("title")?;
    let body = args.opt_str("body")?;
    let parent = args.opt_i64("parent")?;
    args.finish()?;
    write_tool(store, request, move |tx| {
        let detail = documents::create_document(
            tx,
            now_millis(),
            &p,
            &key,
            NewDocument {
                title,
                body,
                parent,
            },
        )?;
        Ok(made(
            format!(
                "Created document {} {:?}",
                detail.document.id, detail.document.title
            ),
            js(&detail),
        ))
    })
    .await
}

async fn update_document(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let key = args.req_str("project")?;
    let id = args.req_i64("id")?;
    let title = args.opt_str("title")?;
    let body = args.opt_str("body")?;
    let parent = args.patch("parent", as_i64)?;
    let base_revision = args.opt_i64("base_revision")?;
    args.finish()?;
    if title.is_none() && body.is_none() && parent.is_none() {
        return Err("nothing to change: pass title, body or parent".into());
    }
    write_tool(store, request, move |tx| {
        let detail = documents::update_document(
            tx,
            now_millis(),
            &p,
            &key,
            id,
            DocumentPatch {
                title,
                body,
                parent,
                base_revision,
            },
        )?;
        let mut data = js(&detail);
        shorten(&mut data, "body", DEFAULT_BODY_CHARS);
        Ok(made(
            format!(
                "Updated document {} {:?}, now revision {}",
                detail.document.id, detail.document.title, detail.document.revision
            ),
            data,
        ))
    })
    .await
}

// ---- contexts ----

/// The agent a context tool addresses: the `agent` argument, else the caller's
/// own registry entry.
fn context_agent(conn: &Connection, p: &Principal, agent: Option<i64>) -> Result<i64, StoreError> {
    match agent {
        Some(id) => Ok(id),
        None => contexts::agent_id_of(conn, p)?.ok_or_else(|| {
            StoreError::from(Rejection::Invalid(
                "pass `agent`: you are not a registered agent".into(),
            ))
        }),
    }
}

async fn list_contexts(store: &Store, p: Principal, mut args: Args) -> Outcome {
    let agent = args.opt_i64("agent")?;
    let archived = args.opt_bool("archived")?.unwrap_or(false);
    args.finish()?;
    let list = store
        .read(move |c| {
            let agent = context_agent(c, &p, agent)?;
            contexts::list_contexts(c, &p, agent, archived)
        })
        .await
        .map_err(describe)?;
    let names: Vec<&str> = list.iter().map(|c| c.name.as_str()).collect();
    done(
        format!("{} context(s): {}", list.len(), names.join(", ")),
        json!({ "contexts": list.iter().map(js).collect::<Vec<_>>() }),
    )
}

async fn get_context_rules(store: &Store, p: Principal, mut args: Args) -> Outcome {
    let agent = args.opt_i64("agent")?;
    args.finish()?;
    let rules = store
        .read(move |c| {
            let agent = context_agent(c, &p, agent)?;
            contexts::get_rules(c, &p, agent)
        })
        .await
        .map_err(describe)?;
    done(
        format!(
            "{} rule(s), default context {}",
            rules.rules.len(),
            rules.default_context.as_deref().unwrap_or("none")
        ),
        js(&rules),
    )
}

async fn set_context_rules(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let agent = args.opt_i64("agent")?;
    let list = args
        .take("rules")
        .ok_or_else(|| "argument `rules` is required".to_string())?;
    let rules: Vec<contexts::Rule> = serde_json::from_value(list)
        .map_err(|err| expected("rules", &format!("an array of rules ({err})")))?;
    let default_context = args.opt_str("default_context")?;
    args.finish()?;
    write_tool(store, request, move |tx| {
        let agent = context_agent(tx, &p, agent)?;
        let saved = contexts::set_rules(
            tx,
            now_millis(),
            &p,
            agent,
            contexts::Rules {
                rules,
                default_context,
            },
        )?;
        Ok(made(
            format!(
                "Agent {agent} has {} context rule(s), default context {}",
                saved.rules.len(),
                saved.default_context.as_deref().unwrap_or("none")
            ),
            js(&saved),
        ))
    })
    .await
}

async fn create_context(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let agent = args.opt_i64("agent")?;
    let name = args.req_str("name")?;
    let instructions = args.opt_str("instructions")?;
    args.finish()?;
    write_tool(store, request, move |tx| {
        let agent = context_agent(tx, &p, agent)?;
        let context = contexts::create_context(
            tx,
            now_millis(),
            &p,
            agent,
            NewContext { name, instructions },
        )?;
        Ok(made(
            format!("Created context {} {:?}", context.id, context.name),
            js(&context),
        ))
    })
    .await
}

async fn update_context(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let id = args.req_i64("id")?;
    let name = args.opt_str("name")?;
    let instructions = args.opt_str("instructions")?;
    args.finish()?;
    if name.is_none() && instructions.is_none() {
        return Err("nothing to change: pass name or instructions".into());
    }
    write_tool(store, request, move |tx| {
        let context = contexts::update_context(
            tx,
            now_millis(),
            &p,
            id,
            ContextPatch { name, instructions },
        )?;
        Ok(made(
            format!(
                "Context {} {:?}, instructions version {}",
                context.id, context.name, context.instructions_version
            ),
            js(&context),
        ))
    })
    .await
}

async fn approve_context_instructions(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let id = args.req_i64("id")?;
    let version = args.req_i64("version")?;
    args.finish()?;
    write_tool(store, request, move |tx| {
        let context = contexts::approve_instructions(tx, now_millis(), &p, id, version)?;
        Ok(made(
            format!(
                "Instructions of context {} {:?} approved at version {}",
                context.id, context.name, context.instructions_version
            ),
            js(&context),
        ))
    })
    .await
}

async fn context_change(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
    reset: bool,
) -> Outcome {
    let id = args.req_i64("id")?;
    args.finish()?;
    write_tool(store, request, move |tx| {
        let (context, verb) = if reset {
            (contexts::reset_context(tx, now_millis(), &p, id)?, "Reset")
        } else {
            (
                contexts::archive_context(tx, now_millis(), &p, id)?,
                "Archived",
            )
        };
        Ok(made(
            format!("{verb} context {} {:?}", context.id, context.name),
            js(&context),
        ))
    })
    .await
}

// ---- automations ----

fn take_actions(args: &mut Args) -> Result<Option<Vec<Value>>, String> {
    match args.take("actions") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(list)) => Ok(Some(list)),
        Some(_) => Err(expected("actions", "an array of action objects")),
    }
}

fn take_condition(args: &mut Args) -> Result<Option<Value>, String> {
    match args.take("condition") {
        None | Some(Value::Null) => Ok(None),
        Some(value @ Value::Object(_)) => Ok(Some(value)),
        Some(_) => Err(expected("condition", "an object")),
    }
}

async fn list_automations(store: &Store, mut args: Args) -> Outcome {
    let project = args.req_str("project")?;
    args.finish()?;
    let rules = store
        .read(move |c| rule_view::list_rules(c, &project))
        .await
        .map_err(describe)?;
    let names: Vec<String> = rules
        .iter()
        .map(|r| {
            format!(
                "{} {}{}",
                r.id,
                r.name,
                if r.enabled { "" } else { " (off)" }
            )
        })
        .collect();
    done(
        format!("{} rule(s): {}", rules.len(), names.join(", ")),
        json!({ "automations": rules.iter().map(js).collect::<Vec<_>>() }),
    )
}

async fn get_automation(store: &Store, mut args: Args) -> Outcome {
    let project = args.req_str("project")?;
    let id = args.req_i64("id")?;
    args.finish()?;
    let rule = store
        .read(move |c| rule_view::get_rule(c, &project, id))
        .await
        .map_err(describe)?;
    done(format!("Rule {} {:?}", rule.id, rule.name), js(&rule))
}

async fn create_automation(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let project = args.req_str("project")?;
    let name = args.req_str("name")?;
    let trigger = args.req_str("trigger")?;
    let condition = take_condition(&mut args)?;
    let actions =
        take_actions(&mut args)?.ok_or_else(|| "argument `actions` is required".to_string())?;
    let enabled = args.opt_bool("enabled")?;
    args.finish()?;
    write_tool(store, request, move |tx| {
        let rule = rule_view::create_rule(
            tx,
            now_millis(),
            &p,
            &project,
            NewRule {
                name,
                trigger: automations::Trigger { event: trigger },
                condition,
                actions,
                enabled,
            },
        )?;
        Ok(made(
            format!("Created rule {} {:?}", rule.id, rule.name),
            js(&rule),
        ))
    })
    .await
}

async fn update_automation(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let project = args.req_str("project")?;
    let id = args.req_i64("id")?;
    let name = args.opt_str("name")?;
    let trigger = args
        .opt_str("trigger")?
        .map(|event| automations::Trigger { event });
    let condition = take_condition(&mut args)?;
    let actions = take_actions(&mut args)?;
    args.finish()?;
    if name.is_none() && trigger.is_none() && condition.is_none() && actions.is_none() {
        return Err("nothing to change: pass name, trigger, condition or actions".into());
    }
    write_tool(store, request, move |tx| {
        let rule = rule_view::update_rule(
            tx,
            now_millis(),
            &p,
            &project,
            id,
            RulePatch {
                name,
                trigger,
                condition,
                actions,
            },
        )?;
        Ok(made(
            format!("Rule {} {:?} updated", rule.id, rule.name),
            js(&rule),
        ))
    })
    .await
}

async fn set_automation_enabled(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
    enabled: bool,
) -> Outcome {
    let project = args.req_str("project")?;
    let id = args.req_i64("id")?;
    args.finish()?;
    write_tool(store, request, move |tx| {
        let rule = rule_view::set_enabled(tx, now_millis(), &p, &project, id, enabled)?;
        Ok(made(
            format!(
                "Rule {} {:?} is {}",
                rule.id,
                rule.name,
                if rule.enabled { "on" } else { "off" }
            ),
            js(&rule),
        ))
    })
    .await
}

async fn delete_automation(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let project = args.req_str("project")?;
    let id = args.req_i64("id")?;
    args.finish()?;
    write_tool(store, request, move |tx| {
        rule_view::delete_rule(tx, now_millis(), &p, &project, id)?;
        Ok(made(format!("Deleted rule {id}"), json!({ "deleted": id })))
    })
    .await
}

async fn list_automation_firings(store: &Store, mut args: Args) -> Outcome {
    let project = args.req_str("project")?;
    let rule = args.opt_i64("rule")?;
    let before = args.opt_i64("before")?;
    let limit = args.opt_i64("limit")?;
    args.finish()?;
    let list = store
        .read(move |c| rule_view::list_firings(c, &project, rule, before, limit))
        .await
        .map_err(describe)?;
    let next = list.last().map(|f| f.id);
    done(
        format!("{} firing(s)", list.len()),
        json!({ "firings": list.iter().map(js).collect::<Vec<_>>(), "next_before": next }),
    )
}

// ---- agent workflows ----

fn take_definition(args: &mut Args) -> Result<Value, String> {
    match args.take("definition") {
        Some(value @ Value::Object(_)) => Ok(value),
        Some(_) => Err(expected("definition", "an object")),
        None => Err("argument `definition` is required".into()),
    }
}

fn workflow_line(w: &workflows::Workflow) -> String {
    format!(
        "{:?} version {} ({})",
        w.definition.name,
        w.version,
        if w.enabled { "on" } else { "off" }
    )
}

async fn list_workflows(store: &Store, p: Principal, mut args: Args) -> Outcome {
    let project = args.req_str("project")?;
    args.finish()?;
    let list = store
        .read(move |c| workflows::list_workflows(c, &p, &project))
        .await
        .map_err(describe)?;
    let lines: Vec<String> = list.iter().map(workflow_line).collect();
    done(
        format!("{} workflow(s): {}", list.len(), lines.join(", ")),
        json!({ "workflows": list.iter().map(js).collect::<Vec<_>>() }),
    )
}

async fn get_workflow(store: &Store, p: Principal, mut args: Args) -> Outcome {
    let project = args.req_str("project")?;
    let name = args.req_str("name")?;
    args.finish()?;
    let workflow = store
        .read(move |c| workflows::get_workflow(c, &p, &project, &name))
        .await
        .map_err(describe)?;
    done(
        format!("Workflow {}", workflow_line(&workflow)),
        js(&workflow),
    )
}

async fn list_workflow_activity(store: &Store, p: Principal, mut args: Args) -> Outcome {
    let project = args.req_str("project")?;
    let name = args.req_str("name")?;
    let before = args.opt_i64("before")?;
    let limit = args.opt_i64("limit")?;
    args.finish()?;
    let list = store
        .read(move |c| workflow_engine::activity(c, &p, &project, &name, before, limit))
        .await
        .map_err(describe)?;
    let next = list.last().map(|entry| entry.firing.id);
    done(
        format!("{} firing(s)", list.len()),
        json!({ "firings": list.iter().map(js).collect::<Vec<_>>(), "next_before": next }),
    )
}

async fn validate_workflow(store: &Store, p: Principal, mut args: Args) -> Outcome {
    let project = args.req_str("project")?;
    let definition = take_definition(&mut args)?;
    args.finish()?;
    let report = store
        .read(move |c| workflows::check_draft(c, &p, &project, Draft { definition }))
        .await
        .map_err(describe)?;
    done(format!("{} problem(s)", report.problems.len()), js(&report))
}

async fn create_workflow(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let project = args.req_str("project")?;
    let definition = take_definition(&mut args)?;
    args.finish()?;
    write_tool(store, request, move |tx| {
        let workflow =
            workflows::create_workflow(tx, now_millis(), &p, &project, Draft { definition })?;
        Ok(made(
            format!("Created workflow {}", workflow_line(&workflow)),
            js(&workflow),
        ))
    })
    .await
}

async fn export_workflow_template(store: &Store, p: Principal, mut args: Args) -> Outcome {
    let project = args.req_str("project")?;
    let name = args.req_str("name")?;
    let options = ExportOptions {
        name: args.opt_str("template_name")?,
        version: args.opt_i64("version")?,
        description: args.opt_str("description")?,
    };
    args.finish()?;
    let template = store
        .read(move |c| workflow_templates::export(c, &p, &project, &name, options))
        .await
        .map_err(describe)?;
    done(
        format!(
            "Template {:?} version {} with the roles {}",
            template.name,
            template.version,
            template.roles.join(", ")
        ),
        js(&template),
    )
}

async fn import_workflow_template(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let project = args.req_str("project")?;
    let template = match args.take("template") {
        Some(value @ (Value::Object(_) | Value::String(_))) => value,
        Some(_) => {
            return Err(expected(
                "template",
                "an object, \"starter\", \"batch-check\" or \"card-webhook\"",
            ));
        }
        None => return Err("argument `template` is required".into()),
    };
    let roles = match args.take("roles") {
        None | Some(Value::Null) => Default::default(),
        Some(value) => serde_json::from_value(value).map_err(|_| {
            expected(
                "roles",
                "an object of agent names or {\"create\": {..}} objects",
            )
        })?,
    };
    let webhooks = match args.take("webhooks") {
        None | Some(Value::Null) => Default::default(),
        Some(value) => serde_json::from_value(value)
            .map_err(|_| expected("webhooks", "an object of webhook names"))?,
    };
    let import = Import {
        template,
        roles,
        webhooks,
        name: args.opt_str("name")?,
        plan_document: args.opt_i64("plan_document")?,
        update: args.opt_i64("update")?,
    };
    args.finish()?;
    write_tool(store, request, move |tx| {
        let imported = workflow_templates::import(tx, now_millis(), &p, &project, import)?;
        let done = match &imported.update {
            None => "Imported",
            Some(update) if update.applied => "Updated",
            Some(_) => "Nothing changed; an update is offered for",
        };
        Ok(made(
            format!(
                "{done} workflow {} from template {:?} version {}",
                workflow_line(&imported.workflow),
                imported.template,
                imported.template_version
            ),
            js(&imported),
        ))
    })
    .await
}

async fn update_workflow(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let project = args.req_str("project")?;
    let name = args.req_str("name")?;
    let version = args.req_i64("version")?;
    let definition = take_definition(&mut args)?;
    args.finish()?;
    write_tool(store, request, move |tx| {
        let edit = Edit {
            version,
            definition,
        };
        let workflow = workflows::update_workflow(tx, now_millis(), &p, &project, &name, edit)?;
        Ok(made(
            format!("Saved workflow {}", workflow_line(&workflow)),
            js(&workflow),
        ))
    })
    .await
}

async fn set_workflow_enabled(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
    enabled: bool,
) -> Outcome {
    let project = args.req_str("project")?;
    let name = args.req_str("name")?;
    args.finish()?;
    write_tool(store, request, move |tx| {
        let workflow = workflows::set_enabled(tx, now_millis(), &p, &project, &name, enabled)?;
        Ok(made(
            format!("Workflow {}", workflow_line(&workflow)),
            js(&workflow),
        ))
    })
    .await
}

/// Canceling runs needs the runner, so `stop_runs` is left to the REST call.
async fn pause_workflow(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let project = args.req_str("project")?;
    let name = args.req_str("name")?;
    let reason = args.req_str("reason")?;
    args.finish()?;
    write_tool(store, request, move |tx| {
        let pause = PauseRequest {
            reason,
            stop_runs: false,
        };
        let paused = workflows::pause(tx, now_millis(), &p, &project, &name, pause)?;
        Ok(made(
            format!("Paused workflow {}", workflow_line(&paused.workflow)),
            js(&paused),
        ))
    })
    .await
}

async fn resume_workflow(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let project = args.req_str("project")?;
    let name = args.req_str("name")?;
    args.finish()?;
    write_tool(store, request, move |tx| {
        let resumed = workflows::resume(tx, now_millis(), &p, &project, &name)?;
        Ok(made(
            format!(
                "Workflow {} is not paused; it held {} action(s) and {} queued run(s); {} change(s) were made meanwhile",
                workflow_line(&resumed.workflow),
                resumed.held.len(),
                resumed.held_runs.len(),
                resumed.changes.len() as i64 + resumed.omitted_changes
            ),
            js(&resumed),
        ))
    })
    .await
}

async fn delete_workflow(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let project = args.req_str("project")?;
    let name = args.req_str("name")?;
    args.finish()?;
    write_tool(store, request, move |tx| {
        workflows::delete_workflow(tx, now_millis(), &p, &project, &name)?;
        Ok(made(
            format!("Deleted workflow {name:?}"),
            json!({ "deleted": name }),
        ))
    })
    .await
}

// ---- webhooks ----

fn take_kinds(args: &mut Args) -> Result<Option<Vec<String>>, String> {
    let bad = || expected("kinds", "an array of event kind strings");
    match args.take("kinds") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(list)) => list
            .into_iter()
            .map(|item| item.as_str().map(str::to_string).ok_or_else(bad))
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(bad()),
    }
}

async fn run_webhook(
    store: &Store,
    policy: &UrlPolicy,
    p: Principal,
    name: &str,
    args: Args,
    key: Option<RequestKey>,
) -> Outcome {
    match name {
        "list_webhooks" => list_webhooks(store, p, args).await,
        "get_webhook" => get_webhook(store, p, args).await,
        "create_webhook" => create_webhook(store, policy, p, args, key).await,
        "update_webhook" => update_webhook(store, policy, p, args, key).await,
        "enable_webhook" => set_webhook_enabled(store, p, args, key, true).await,
        "disable_webhook" => set_webhook_enabled(store, p, args, key, false).await,
        "delete_webhook" => delete_webhook(store, p, args, key).await,
        "list_webhook_deliveries" => list_webhook_deliveries(store, p, args).await,
        other => Err(format!("unknown tool {other}")),
    }
}

async fn list_webhooks(store: &Store, p: Principal, mut args: Args) -> Outcome {
    let project = args.req_str("project")?;
    args.finish()?;
    let hooks = store
        .read(move |c| webhooks::list(c, &p, &project))
        .await
        .map_err(describe)?;
    let names: Vec<String> = hooks
        .iter()
        .map(|h| {
            format!(
                "{} {}{}",
                h.id,
                h.name,
                if h.enabled { "" } else { " (off)" }
            )
        })
        .collect();
    done(
        format!("{} webhook(s): {}", hooks.len(), names.join(", ")),
        json!({ "webhooks": hooks.iter().map(js).collect::<Vec<_>>() }),
    )
}

async fn get_webhook(store: &Store, p: Principal, mut args: Args) -> Outcome {
    let project = args.req_str("project")?;
    let id = args.req_i64("id")?;
    args.finish()?;
    let hook = store
        .read(move |c| webhooks::get(c, &p, &project, id))
        .await
        .map_err(describe)?;
    done(format!("Webhook {} {:?}", hook.id, hook.name), js(&hook))
}

async fn create_webhook(
    store: &Store,
    policy: &UrlPolicy,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let project = args.req_str("project")?;
    let name = args.req_str("name")?;
    let url = args.req_str("url")?;
    let kinds = take_kinds(&mut args)?.ok_or_else(|| "argument `kinds` is required".to_string())?;
    let enabled = args.opt_bool("enabled")?;
    args.finish()?;
    let policy = policy.clone();
    write_tool_hiding(store, request, Some("secret"), move |tx| {
        let hook = webhooks::create(
            tx,
            now_millis(),
            &p,
            &project,
            NewWebhook {
                name,
                url,
                kinds,
                enabled,
            },
            &policy,
        )?;
        Ok(made(
            format!(
                "Created webhook {} {:?}; the secret is shown only now",
                hook.webhook.id, hook.webhook.name
            ),
            js(&hook),
        ))
    })
    .await
}

async fn update_webhook(
    store: &Store,
    policy: &UrlPolicy,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let project = args.req_str("project")?;
    let id = args.req_i64("id")?;
    let name = args.opt_str("name")?;
    let url = args.opt_str("url")?;
    let kinds = take_kinds(&mut args)?;
    args.finish()?;
    if name.is_none() && url.is_none() && kinds.is_none() {
        return Err("nothing to change: pass name, url or kinds".into());
    }
    let policy = policy.clone();
    write_tool(store, request, move |tx| {
        let hook = webhooks::update(
            tx,
            now_millis(),
            &p,
            &project,
            id,
            WebhookPatch { name, url, kinds },
            &policy,
        )?;
        Ok(made(
            format!("Webhook {} {:?} updated", hook.id, hook.name),
            js(&hook),
        ))
    })
    .await
}

async fn set_webhook_enabled(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
    enabled: bool,
) -> Outcome {
    let project = args.req_str("project")?;
    let id = args.req_i64("id")?;
    args.finish()?;
    write_tool(store, request, move |tx| {
        let hook = webhooks::set_enabled(tx, now_millis(), &p, &project, id, enabled)?;
        Ok(made(
            format!(
                "Webhook {} {:?} is {}",
                hook.id,
                hook.name,
                if hook.enabled { "on" } else { "off" }
            ),
            js(&hook),
        ))
    })
    .await
}

async fn delete_webhook(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let project = args.req_str("project")?;
    let id = args.req_i64("id")?;
    let force = args.opt_bool("force")?.unwrap_or(false);
    args.finish()?;
    write_tool(store, request, move |tx| {
        if force {
            webhooks::delete_used(tx, now_millis(), &p, &project, id)?;
        } else {
            webhooks::delete(tx, now_millis(), &p, &project, id)?;
        }
        Ok(made(
            format!("Deleted webhook {id}"),
            json!({ "deleted": id }),
        ))
    })
    .await
}

async fn list_webhook_deliveries(store: &Store, p: Principal, mut args: Args) -> Outcome {
    let project = args.req_str("project")?;
    let id = args.req_i64("id")?;
    let delivery = args.opt_i64("delivery")?;
    let state = args.opt_str("state")?;
    let before = args.opt_i64("before")?;
    let limit = args.opt_i64("limit")?;
    args.finish()?;
    if let Some(delivery) = delivery {
        let detail = store
            .read(move |c| webhooks::get_delivery(c, &p, &project, id, delivery))
            .await
            .map_err(describe)?;
        return done(
            format!(
                "Delivery {delivery} is {} after {} try(ies)",
                detail.delivery.state, detail.delivery.attempts
            ),
            js(&detail),
        );
    }
    let list = store
        .read(move |c| {
            webhooks::list_deliveries(c, &p, &project, id, state.as_deref(), before, limit)
        })
        .await
        .map_err(describe)?;
    let next = list.last().map(|d| d.id);
    done(
        format!("{} delivery(ies)", list.len()),
        json!({ "deliveries": list.iter().map(js).collect::<Vec<_>>(), "next_before": next }),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn unique(names: &[&str]) -> bool {
        names.iter().collect::<HashSet<_>>().len() == names.len()
    }

    #[test]
    fn tool_names_are_unique_and_schemas_are_objects() {
        let names: Vec<&str> = specs().iter().map(|s| s.name).collect();
        assert!(unique(&names), "{names:?}");
        for spec in specs() {
            assert_eq!(spec.schema["type"], "object", "{}", spec.name);
            assert!(spec.schema["properties"].is_object(), "{}", spec.name);
            let required = spec.schema["required"].as_array().unwrap();
            for name in required {
                assert!(
                    spec.schema["properties"]
                        .get(name.as_str().unwrap())
                        .is_some(),
                    "{}: required {name} is not a property",
                    spec.name
                );
            }
        }
    }

    #[test]
    fn identifiers_parse() {
        assert_eq!(parse_identifier("TRK-12"), Ok(("TRK".into(), 12)));
        assert_eq!(parse_identifier("MY-KEY-3"), Ok(("MY-KEY".into(), 3)));
        assert!(parse_identifier("TRK").is_err());
        assert!(parse_identifier("-3").is_err());
        assert!(parse_identifier("TRK-x").is_err());
    }
}
