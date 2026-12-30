//! Agent workflows as saved data: which agents of a project do what, and in
//! which order. This module stores and checks definitions; it runs nothing.
//!
//! A workflow belongs to a project. A **node** is a role bound to an agent
//! (with an optional context, a first-message layer, narrowed rights, a scope
//! and optional batching). A **link** is a rule: when an event happens (the
//! triggers of [`crate::automations`]) and its condition holds (the same
//! condition grammar), do an action, usually start the run of a node. A link
//! without `from` listens to any event of the project; a link with `from`
//! listens to events of that node's work.
//!
//! The whole definition ([`Definition`]) is read and written as one document.
//! `version` rises on every edit and an edit names the version it started
//! from. A new workflow is disabled; only enabled ones are returned by
//! [`enabled_workflows`], so a disabled workflow does nothing.
//!
//! # What is refused
//!
//! [`validate`] returns every problem with its JSON path: an unknown agent, or
//! one not registered for the project; an unknown or archived context (unless
//! the node sets `create_context` and the agent can have another one); rights
//! or a scope wider than the agent's own; a node no chain of links from an
//! event reaches; a link to or from an unknown node; a cycle without a round
//! limit (`round_limit` on a link of the cycle, or on the workflow); a missing
//! budget; duplicate keys and exceeded size caps.
//!
//! # Permissions
//!
//! Owners and members manage workflows, and extensions with
//! `workflows.manage`. A registered agent reads and writes them only with
//! `manage_workflows` and only in its projects. Turning a workflow on
//! authorises its nodes, so neither an agent nor an extension may do that, nor
//! edit or delete a workflow that is on.
//!
//! # Events
//!
//! Entity kind `workflow`, written in the transaction of the change:
//! `workflow.created`, `.updated`, `.enabled`, `.disabled`, `.deleted`. The
//! payload names the workflow, its version and its nodes; of a message layer
//! only the length is logged. `workflow.paused` and `.resumed` name the
//! workflow and what was stopped or held.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::StoreError;
use crate::auth::{Principal, Role};
use crate::automations::{TRIGGERS, check_condition};
use crate::idea_planner;
use crate::projects::{Project, Rejection, conflict, emit_as, get_project, invalid, not_found};
use crate::validation_policy::Trigger;
use crate::workflow_checks;

mod convert;
pub mod initiative_switch;
pub mod rule_view;
pub(crate) mod switch;
pub(crate) mod validation_switch;

pub use convert::convert_rule;

pub const MAX_NAME_CHARS: usize = 80;
pub const MAX_DESCRIPTION_CHARS: usize = 1000;
pub const MAX_NODES: usize = 30;
pub const MAX_LINKS: usize = 60;
pub const MAX_KEY_CHARS: usize = 40;
pub const MAX_MESSAGE_CHARS: usize = 8000;
pub const MAX_DEFINITION_BYTES: usize = 128 * 1024;
pub const MAX_TEXT_CHARS: usize = 2000;
pub const MAX_ROUNDS: i64 = 1000;
pub const DEFAULT_SETTLE_SECONDS: i64 = 120;
pub const MAX_SETTLE_SECONDS: i64 = 86_400;
const MAX_LIMIT: i64 = 1_000_000_000_000;
const MAX_CAP: i64 = 10_000;
const MAX_WINDOW_SECONDS: i64 = 7 * 86_400;
const MAX_SCOPE: usize = 100;

/// What a node may be allowed to do. The first five come with being a
/// registered agent of the project; the others need the agent's own flag.
pub const RIGHTS: &[&str] = &[
    "read",
    "comment",
    "move",
    "create_cards",
    "delegate",
    "manage_contexts",
    "manage_automations",
    "manage_workflows",
    // Counts for the project's triage agent only, which the call itself checks.
    "triage",
    // Attaching options to a removal request of the run's card, nothing more.
    "removal_review",
    // Counts on an idea's planning card only, which the call itself checks.
    "plan_ideas",
];

// ---- the model ----

/// At least one limit must be set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_runs_per_day: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_micros_per_day: Option<i64>,
    /// Per workflow run: one pass of work through the links.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_runs_per_workflow_run: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_micros_per_workflow_run: Option<i64>,
}

/// How many cards and links nodes may create.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Caps {
    pub cards_per_run: i64,
    pub cards_per_day: i64,
    pub links_per_run: i64,
    pub links_per_day: i64,
}

impl Default for Caps {
    fn default() -> Self {
        Caps {
            cards_per_run: 10,
            cards_per_day: 50,
            links_per_run: 20,
            links_per_day: 100,
        }
    }
}

/// What a node sees. An empty list does not narrow.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NodeScope {
    pub projects: Vec<String>,
    pub labels: Vec<i64>,
    /// Issue numbers of the workflow's project.
    pub cards: Vec<i64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchMode {
    #[default]
    None,
    Count,
    Window,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Batch {
    pub mode: BatchMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_seconds: Option<i64>,
    /// The most items one batch takes. Absent: see [`Batch::effective_cap`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cap: Option<i64>,
    /// The link (from this node) a failed item goes back along.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_link: Option<String>,
}

/// The cap of a batch that names none, unless its count is higher.
pub const DEFAULT_BATCH_CAP: i64 = 20;
pub const MAX_BATCH_CAP: i64 = 100;

impl Batch {
    pub fn effective_cap(&self) -> i64 {
        self.cap
            .unwrap_or_else(|| self.count.unwrap_or(0).max(DEFAULT_BATCH_CAP))
            .clamp(1, MAX_BATCH_CAP)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Node {
    pub key: String,
    /// What the node is for, kept apart from the agent that fills it.
    pub role: String,
    /// The agent's name.
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// The context may be missing now and is made on first use.
    #[serde(default)]
    pub create_context: bool,
    #[serde(default)]
    pub message: String,
    /// Absent: `read` only.
    #[serde(default = "read_only")]
    pub rights: Vec<String>,
    #[serde(default)]
    pub scope: NodeScope,
    #[serde(default)]
    pub batch: Batch,
    /// The engine runs this node to check the [plan](crate::workflow_plan)
    /// before it hands out work; no link starts it or follows from it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub validator: bool,
}

fn read_only() -> Vec<String> {
    vec!["read".into()]
}

/// The `agent` of a `start_agent` block that starts whichever team has the card
/// when the block acts. No user can be called this. While the card has no team
/// the block waits for one.
pub const CARD_TEAM: &str = "@card";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LinkAction {
    /// Start a run of the node in `to`.
    StartNode,
    CreateCard {
        title: String,
        column_id: i64,
        #[serde(default)]
        description: String,
        /// Absent: the type of the card whose event matched, else the default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        type_id: Option<i64>,
        /// Whether a card made for a completed initiative joins it.
        #[serde(default = "yes", skip_serializing_if = "is_yes")]
        in_initiative: bool,
    },
    /// Hand the card to the agent of the node in `to`.
    Delegate,
    Comment {
        text: String,
    },
    Move {
        column_id: i64,
    },
    /// Blocks only, as are the label actions.
    Assign {
        /// `null` unassigns; it must be written.
        #[serde(deserialize_with = "Option::deserialize")]
        assignee_id: Option<i64>,
    },
    AddLabel {
        label_id: i64,
    },
    RemoveLabel {
        label_id: i64,
    },
    /// Blocks only: sends the card and the trigger to a saved webhook.
    SendWebhook {
        /// The webhook's name. Its URL and secret are never in a definition.
        webhook: String,
    },
    /// Blocks only: queues a validation run of a test definition on the card's
    /// revision. The blocks after it follow by how the run ends.
    RunTest {
        /// The definition's name. Its command is never in a workflow.
        definition: String,
    },
    /// Blocks only, and never fired: says which tests are due at the block's
    /// event, as a validation rule does. See [`crate::workflow_checks`].
    RequireTests {
        /// Names; empty only to replace with nothing.
        #[serde(default)]
        definitions: Vec<String>,
        /// Drops what broader scopes require at this event.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        replace: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        postpone_to: Option<Trigger>,
        /// A path or `@name`; absent with `issue` absent: the whole project.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        area: Option<String>,
        /// The number of the one task it is about.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        issue: Option<i64>,
    },
    /// Blocks only, and never fired: while its condition holds, a card may not
    /// enter the column it is going to. See [`crate::move_rules`].
    RefuseMove {
        /// What the person or agent refused is told.
        message: String,
    },
    /// Blocks only: asks a team for advice on the card, as a person's mention
    /// does. See [`crate::questions`].
    AskTeam {
        /// The team's agent, by name.
        agent: String,
        question: String,
    },
    /// Blocks only: starts a run of an agent on the card, with no node.
    StartAgent {
        /// The agent's name, or [`CARD_TEAM`].
        agent: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<String>,
        /// The first-message layer of the run.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        message: String,
    },
}

fn yes() -> bool {
    true
}

fn is_yes(value: &bool) -> bool {
    *value
}

impl LinkAction {
    /// The event kind this action writes, for actions on the board.
    fn writes(&self) -> Option<&'static str> {
        match self {
            LinkAction::StartNode
            | LinkAction::Delegate
            | LinkAction::StartAgent { .. }
            | LinkAction::SendWebhook { .. }
            | LinkAction::RunTest { .. }
            | LinkAction::RequireTests { .. }
            | LinkAction::RefuseMove { .. }
            // Its comment sets no link off.
            | LinkAction::AskTeam { .. } => None,
            LinkAction::CreateCard { .. } => Some("issue.created"),
            LinkAction::Comment { .. } => Some("comment.created"),
            LinkAction::Move { .. } => Some("issue.moved"),
            LinkAction::Assign { .. }
            | LinkAction::AddLabel { .. }
            | LinkAction::RemoveLabel { .. } => Some("issue.updated"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// The event kind. Empty for a block after another, which has `after`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub on: String,
    /// The key of the action block this one follows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// Which end of the test in `after` this block follows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<Branch>,
    #[serde(default = "always")]
    pub condition: Value,
    pub action: LinkAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default)]
    pub requires_confirmation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round_limit: Option<i64>,
    /// How long the link waits before it acts, gathering further events for
    /// the same card. Absent: [`DEFAULT_SETTLE_SECONDS`]; 0: no wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settle_seconds: Option<i64>,
}

impl Link {
    /// An action block: no node's work leads to it and no node acts for it, so
    /// the automation user does it.
    pub fn is_block(&self) -> bool {
        self.from.is_none()
            && self.to.is_none()
            && !matches!(self.action, LinkAction::StartNode | LinkAction::Delegate)
    }

    pub fn settle_millis(&self) -> i64 {
        // A block after another goes on at once unless it asks to wait.
        let unset = if self.after.is_some() {
            0
        } else {
            DEFAULT_SETTLE_SECONDS
        };
        self.settle_seconds
            .unwrap_or(unset)
            .clamp(0, MAX_SETTLE_SECONDS)
            * 1000
    }

    /// Whether it only states which tests are due: the engine never fires it.
    pub fn requires_tests(&self) -> bool {
        matches!(self.action, LinkAction::RequireTests { .. })
    }

    /// Whether it only states a rule about moves: the engine never fires it.
    pub fn refuses_moves(&self) -> bool {
        matches!(self.action, LinkAction::RefuseMove { .. })
    }

    /// Whether it is read where its rule applies instead of being followed.
    pub fn declares(&self) -> bool {
        self.requires_tests() || self.refuses_moves()
    }

    /// Whether this block is applied together with the one before it: it comes
    /// after one, and neither waits nor asks a person.
    pub fn joined(&self) -> bool {
        self.after.is_some()
            && self.branch.is_none()
            && self.settle_millis() == 0
            && !self.requires_confirmation
    }
}

/// How a test ended, as the block after it sees it. A run that gave no verdict
/// is a `Fail`: only a passing run may take the pass side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Branch {
    Pass,
    Fail,
}

fn always() -> Value {
    json!({})
}

/// How many changes by people to the board, within how long, pause a workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Burst {
    pub changes: i64,
    pub window_seconds: i64,
}

impl Default for Burst {
    fn default() -> Self {
        Self {
            changes: DEFAULT_BURST_CHANGES,
            window_seconds: DEFAULT_BURST_SECONDS,
        }
    }
}

pub const DEFAULT_BURST_CHANGES: i64 = 10;
pub const DEFAULT_BURST_SECONDS: i64 = 300;
const MAX_BURST_CHANGES: i64 = 1000;
const MAX_BURST_SECONDS: i64 = 86_400;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Definition {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// The round limit of every cycle whose links set none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round_limit: Option<i64>,
    #[serde(default)]
    pub budget: Budget,
    #[serde(default)]
    pub caps: Caps,
    /// A card carrying this label is held: the workflow ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_label: Option<i64>,
    #[serde(default)]
    pub burst: Burst,
    /// The document the workflow works from: a person's edit of it pauses the
    /// workflow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_document: Option<i64>,
    /// With `plan_document` it names the workflow's plan: the cards carrying
    /// this label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_label: Option<i64>,
    #[serde(default)]
    pub nodes: Vec<Node>,
    #[serde(default)]
    pub links: Vec<Link>,
}

impl Definition {
    /// The blocks after the link `key`, in order.
    pub fn followers(&self, key: &str) -> Vec<Link> {
        let mut out: Vec<Link> = Vec::new();
        let mut at = key;
        while out.len() < self.links.len() {
            let next = self
                .links
                .iter()
                .find(|l| l.after.as_deref() == Some(at) && l.branch.is_none());
            let Some(next) = next else {
                break;
            };
            at = &next.key;
            out.push(next.clone());
        }
        out
    }

    /// The branches of the test block `key`, each with the blocks after it.
    pub fn branches(&self, key: &str) -> Vec<Vec<Link>> {
        self.links
            .iter()
            .filter(|l| l.after.as_deref() == Some(key) && l.branch.is_some())
            .map(|head| {
                let mut chain = vec![head.clone()];
                chain.extend(self.followers(&head.key));
                chain
            })
            .collect()
    }

    /// The link `key` and all that may follow it, through every branch.
    fn tree(&self, key: &str) -> Vec<&Link> {
        let mut out: Vec<&Link> = self.links.iter().filter(|l| l.key == key).collect();
        let mut at = 0;
        while at < out.len() && out.len() <= self.links.len() {
            let parent = &out[at].key;
            out.extend(
                self.links
                    .iter()
                    .filter(|l| l.after.as_ref() == Some(parent)),
            );
            at += 1;
        }
        out
    }

    /// Whether following it can make the server run a test's command.
    pub(crate) fn runs_tests(&self) -> bool {
        self.requires_tests()
            || self
                .links
                .iter()
                .any(|l| matches!(l.action, LinkAction::RunTest { .. }))
    }

    /// Whether it says which tests are due, as the validation policy does.
    pub(crate) fn requires_tests(&self) -> bool {
        self.links.iter().any(Link::requires_tests)
    }

    /// The keys and messages of the rules about moves it holds, which turning
    /// it off or deleting it removes.
    pub fn move_rules(&self) -> Vec<(&str, &str)> {
        self.links
            .iter()
            .filter_map(|l| match &l.action {
                LinkAction::RefuseMove { message } => Some((l.key.as_str(), message.as_str())),
                _ => None,
            })
            .collect()
    }
}

/// The event a `refuse_move` block is on. It is never written to the log: the
/// move asks the block before it happens.
pub const MOVING: &str = "issue.moving";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Workflow {
    pub id: i64,
    pub project: String,
    pub enabled: bool,
    pub version: i64,
    pub definition: Definition,
    /// Where the editor draws the nodes; not part of the definition.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub layout: crate::workflow_layout::Layout,
    pub created_by: i64,
    pub updated_by: i64,
    pub created: i64,
    pub updated: i64,
    /// Why an upgrade switched the workflow off; empty otherwise.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub off_reason: String,
    /// The version at which the workflow took over an automation rule.
    #[serde(skip)]
    pub from_rule_version: Option<i64>,
    /// Set while the workflow is paused.
    pub paused: Option<Pause>,
    /// The plan as it is now; only [`get_workflow`] reads it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<crate::workflow_plan::Plan>,
}

/// Who paused a workflow, when and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Pause {
    /// The user's name; absent when the workflow paused itself.
    pub by: Option<String>,
    pub by_id: Option<i64>,
    pub at: i64,
    pub reason: String,
}

/// The body of a pause.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PauseRequest {
    pub reason: String,
    /// Also cancel the runs of the workflow that are going. Only a person.
    #[serde(default)]
    pub stop_runs: bool,
}

/// The body of accepting a plan.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptPlan {
    /// The plan version the person looked at.
    pub version: String,
}

/// What a pause did.
#[derive(Debug, Clone, Serialize)]
pub struct Paused {
    pub workflow: Workflow,
    /// The runs it canceled; their processes are the caller's to end.
    pub stopped_runs: Vec<i64>,
}

/// What a resume found waiting.
#[derive(Debug, Clone, Serialize)]
pub struct Resumed {
    pub workflow: Workflow,
    /// The link actions held back, one per link and card unless one was already
    /// confirmed. Each is now decided against the board as it is.
    pub held: Vec<crate::workflow_engine::Activity>,
    /// The runs that were queued and may start again.
    pub held_runs: Vec<i64>,
    /// The changes of the board and the plan document made while paused, oldest
    /// first; for information, nothing is replayed from them.
    pub changes: Vec<crate::workflow_auto_pause::Change>,
    /// How many older changes `changes` leaves out.
    pub omitted_changes: i64,
}

/// The body of a create or a validate call.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Draft {
    pub definition: Value,
}

/// The body of an edit: `version` is the version the edit started from.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    pub version: i64,
    pub definition: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    /// Where in the definition, such as `nodes[1].agent`.
    pub path: String,
    pub message: String,
}

/// The answer of a validate call.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    pub valid: bool,
    pub problems: Vec<Problem>,
    /// The definition with its defaults filled in, when it could be read.
    pub definition: Option<Definition>,
}

// ---- validation ----

/// What the project knows about an agent a node names.
#[derive(Debug, Clone, Default)]
pub struct KnownAgent {
    pub user_id: i64,
    pub projects: Vec<String>,
    pub single_context: bool,
    pub manage_contexts: bool,
    pub manage_automations: bool,
    pub manage_workflows: bool,
    /// Lowercased context name to whether it is active.
    pub contexts: BTreeMap<String, bool>,
}

/// Everything outside a definition that its validity depends on.
#[derive(Debug, Clone, Default)]
pub struct World {
    pub project: String,
    /// By lowercased name.
    pub agents: BTreeMap<String, KnownAgent>,
    pub columns: BTreeSet<i64>,
    pub labels: BTreeSet<i64>,
    pub documents: BTreeSet<i64>,
    pub types: BTreeSet<i64>,
    pub users: BTreeSet<i64>,
    /// Names of the project's webhooks, lowercased (ASCII, as they are unique).
    pub webhooks: BTreeSet<String>,
    /// Names of the project's test definitions, lowercased (ASCII, likewise).
    pub tests: BTreeSet<String>,
    /// The definition took over an automation rule and is unchanged since.
    pub unbudgeted: bool,
}

#[derive(Default)]
struct Problems(Vec<Problem>);

impl Problems {
    fn add(&mut self, path: impl Into<String>, message: impl Into<String>) {
        self.0.push(Problem {
            path: path.into(),
            message: message.into(),
        });
    }

    fn range(&mut self, path: &str, value: Option<i64>, max: i64) {
        if let Some(value) = value
            && !(1..=max).contains(&value)
        {
            self.add(path, format!("must be 1-{max}"));
        }
    }

    fn text(&mut self, path: String, text: &str, min: usize, max: usize) {
        let len = text.trim().chars().count();
        if len < min || text.chars().count() > max || text.contains('\0') {
            self.add(path, format!("must be {min}-{max} characters"));
        }
    }
}

fn good_key(key: &str) -> bool {
    (1..=MAX_KEY_CHARS).contains(&key.len())
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Every problem of a definition, with its path. Empty: it may be saved.
pub fn validate(def: &Definition, world: &World) -> Vec<Problem> {
    let mut p = Problems::default();
    let name = def.name.trim();
    if name.is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || name
            .chars()
            .any(|c| c.is_control() || c == '/' || c == '\\')
        || name.eq_ignore_ascii_case("validate")
        || name == "."
        || name == ".."
    {
        p.add(
            "name",
            format!(
                "must be 1-{MAX_NAME_CHARS} characters without '/', '\\' or control characters, \
                 and not \"validate\""
            ),
        );
    }
    p.text(
        "description".into(),
        &def.description,
        0,
        MAX_DESCRIPTION_CHARS,
    );
    p.range("round_limit", def.round_limit, MAX_ROUNDS);
    if let Some(label) = def.hold_label
        && !world.labels.contains(&label)
    {
        p.add(
            "hold_label",
            format!("{label} is not a label of this project"),
        );
    }
    p.range("burst.changes", Some(def.burst.changes), MAX_BURST_CHANGES);
    p.range(
        "burst.window_seconds",
        Some(def.burst.window_seconds),
        MAX_BURST_SECONDS,
    );
    if let Some(document) = def.plan_document
        && !world.documents.contains(&document)
    {
        p.add(
            "plan_document",
            format!("{document} is not a document of this project"),
        );
    }
    if let Some(label) = def.plan_label {
        if !world.labels.contains(&label) {
            p.add(
                "plan_label",
                format!("{label} is not a label of this project"),
            );
        }
        if def.plan_document.is_none() {
            p.add("plan_label", "a plan needs a plan_document too");
        }
    }

    let b = &def.budget;
    let limits = [
        ("budget.max_runs_per_day", b.max_runs_per_day),
        ("budget.max_cost_micros_per_day", b.max_cost_micros_per_day),
        (
            "budget.max_runs_per_workflow_run",
            b.max_runs_per_workflow_run,
        ),
        (
            "budget.max_cost_micros_per_workflow_run",
            b.max_cost_micros_per_workflow_run,
        ),
    ];
    let needs_budget =
        !def.nodes.is_empty() || def.links.iter().any(|l| starts_run(&l.action, world));
    if needs_budget && !world.unbudgeted && *b == Budget::default() {
        p.add(
            "budget",
            "a workflow needs a budget: set a limit on runs or cost, per day or per workflow run",
        );
    }
    for (path, value) in limits {
        p.range(path, value, MAX_LIMIT);
    }
    for (path, value) in [
        ("caps.cards_per_run", def.caps.cards_per_run),
        ("caps.cards_per_day", def.caps.cards_per_day),
        ("caps.links_per_run", def.caps.links_per_run),
        ("caps.links_per_day", def.caps.links_per_day),
    ] {
        if !(0..=MAX_CAP).contains(&value) {
            p.add(path, format!("must be 0-{MAX_CAP}"));
        }
    }

    if def.nodes.len() > MAX_NODES {
        p.add("nodes", format!("a workflow has at most {MAX_NODES} nodes"));
    } else if def.nodes.is_empty() && def.links.is_empty() {
        p.add("nodes", "a workflow needs a node or an action block");
    }
    if def.links.len() > MAX_LINKS {
        p.add("links", format!("at most {MAX_LINKS} links"));
    }
    // The graph checks below are quadratic; never run them on an oversized one.
    if def.nodes.len() > MAX_NODES || def.links.len() > MAX_LINKS {
        return p.0;
    }

    let mut nodes = BTreeSet::new();
    for (i, node) in def.nodes.iter().enumerate() {
        let at = format!("nodes[{i}]");
        if !good_key(&node.key) {
            p.add(
                format!("{at}.key"),
                format!("a key is 1-{MAX_KEY_CHARS} of a-z, 0-9, '-' and '_'"),
            );
        }
        if !nodes.insert(node.key.as_str()) {
            p.add(
                format!("{at}.key"),
                format!("duplicate node key {:?}", node.key),
            );
        }
        check_node(&mut p, &at, node, def, world);
    }
    check_validator(&mut p, def);

    let mut links = BTreeSet::new();
    for (i, link) in def.links.iter().enumerate() {
        let at = format!("links[{i}]");
        if !good_key(&link.key) {
            p.add(
                format!("{at}.key"),
                format!("a key is 1-{MAX_KEY_CHARS} of a-z, 0-9, '-' and '_'"),
            );
        }
        if !links.insert(link.key.as_str()) {
            p.add(
                format!("{at}.key"),
                format!("duplicate link key {:?}", link.key),
            );
        }
        for (side, target) in [("from", &link.from), ("to", &link.to)] {
            if let Some(target) = target
                && !nodes.contains(target.as_str())
            {
                p.add(
                    format!("{at}.{side}"),
                    format!("points to unknown node {target:?}"),
                );
            }
        }
        // What set off the chain this link is on.
        let trigger = head_of(def, link).map_or("", |head| head.on.as_str());
        if link.branch.is_some() && link.after.is_none() {
            p.add(
                format!("{at}.branch"),
                "only a block after a test has a branch",
            );
        }
        if link.requires_tests() {
            check_requirement(&mut p, &at, link, world);
        } else if link.refuses_moves() {
            check_refusal(&mut p, &at, link);
        } else if link.after.is_some() {
            check_after(&mut p, &at, link, def);
        } else if idea_planner::is_trigger(&link.on) {
            check_planner_link(&mut p, &at, link, def);
        } else if link.on == crate::initiatives::COMPLETED_KIND {
            check_completion_link(&mut p, &at, link, world.unbudgeted);
        } else if !TRIGGERS.contains(&link.on.as_str()) {
            p.add(
                format!("{at}.on"),
                format!(
                    "unknown event {:?}; the events are {}",
                    link.on,
                    TRIGGERS.join(", ")
                ),
            );
        }
        if let Err(why) = check_condition(&link.condition) {
            p.add(format!("{at}.condition"), why);
        }
        p.range(&format!("{at}.round_limit"), link.round_limit, MAX_ROUNDS);
        if link
            .settle_seconds
            .is_some_and(|s| !(0..=MAX_SETTLE_SECONDS).contains(&s))
        {
            p.add(
                format!("{at}.settle_seconds"),
                format!("must be 0-{MAX_SETTLE_SECONDS}"),
            );
        }
        let column = |p: &mut Problems, id: i64| {
            if !world.columns.contains(&id) {
                p.add(
                    format!("{at}.action.column_id"),
                    format!("column {id} is not a column of project {}", world.project),
                );
            }
        };
        if link.is_block() && link.after.is_none() {
            check_block(&mut p, &at, link, def, world);
        }
        match &link.action {
            LinkAction::StartNode | LinkAction::Delegate => {
                if link.to.is_none() {
                    p.add(
                        format!("{at}.to"),
                        "the link points nowhere: this action needs a node",
                    );
                }
                // Without `from` the run this starts can end and trigger the
                // link again, a cycle the node graph does not show.
                if link.from.is_none()
                    && link.on.starts_with("run.")
                    && link.round_limit.or(def.round_limit).is_none()
                {
                    p.add(
                        format!("{at}.round_limit"),
                        "a cycle without a round limit: this link starts a run whenever any run ends",
                    );
                }
            }
            LinkAction::CreateCard {
                title,
                column_id,
                description,
                type_id,
                in_initiative,
            } => {
                if let Some(id) = type_id
                    && !world.types.contains(id)
                {
                    p.add(
                        format!("{at}.action.type_id"),
                        format!("{id} is not an issue type of project {}", world.project),
                    );
                }
                if !in_initiative && trigger != crate::initiatives::COMPLETED_KIND {
                    p.add(
                        format!("{at}.action.in_initiative"),
                        "only a card made for a completed initiative can stay out of it",
                    );
                }
                // A rule's card title may be as long as any card's.
                let longest = if world.unbudgeted {
                    crate::issues::MAX_TITLE_CHARS
                } else {
                    200
                };
                p.text(format!("{at}.action.title"), title, 1, longest);
                p.text(
                    format!("{at}.action.description"),
                    description,
                    0,
                    MAX_TEXT_CHARS,
                );
                column(&mut p, *column_id);
            }
            LinkAction::Comment { text } => {
                p.text(format!("{at}.action.text"), text, 1, MAX_TEXT_CHARS);
            }
            LinkAction::Move { column_id } => column(&mut p, *column_id),
            LinkAction::Assign { assignee_id } => {
                if let Some(id) = assignee_id
                    && !world.users.contains(id)
                {
                    p.add(
                        format!("{at}.action.assignee_id"),
                        format!("{id} is not a user"),
                    );
                }
                check_block_only(&mut p, &at, link);
            }
            LinkAction::AddLabel { label_id } | LinkAction::RemoveLabel { label_id } => {
                if !world.labels.contains(label_id) {
                    p.add(
                        format!("{at}.action.label_id"),
                        format!("{label_id} is not a label of this project"),
                    );
                }
                check_block_only(&mut p, &at, link);
            }
            LinkAction::SendWebhook { webhook } => {
                if !world.webhooks.contains(&webhook.to_ascii_lowercase()) {
                    p.add(
                        format!("{at}.action.webhook"),
                        format!(
                            "there is no webhook named {webhook:?} in project {}",
                            world.project
                        ),
                    );
                }
                check_block_only(&mut p, &at, link);
            }
            LinkAction::RunTest { definition } => {
                if !world
                    .tests
                    .contains(&definition.trim().to_ascii_lowercase())
                {
                    p.add(
                        format!("{at}.action.definition"),
                        format!(
                            "there is no test definition named {definition:?} in project {}",
                            world.project
                        ),
                    );
                }
                check_block_only(&mut p, &at, link);
                if head_of(def, link).is_some_and(|h| h.on == crate::initiatives::COMPLETED_KIND) {
                    p.add(
                        format!("{at}.action"),
                        "a test cannot be run after a completed initiative",
                    );
                }
            }
            // Checked whole above.
            LinkAction::RequireTests { .. } | LinkAction::RefuseMove { .. } => {}
            LinkAction::AskTeam { agent, question } => {
                check_block_only(&mut p, &at, link);
                p.text(format!("{at}.action.question"), question, 1, MAX_TEXT_CHARS);
                if agent == CARD_TEAM {
                    p.add(format!("{at}.action.agent"), "name the team to ask");
                } else {
                    check_start_agent(&mut p, &at, agent, None, "", world);
                }
                check_one_run(&mut p, &at, link, def, trigger);
            }
            LinkAction::StartAgent {
                agent,
                context,
                message,
            } => {
                check_block_only(&mut p, &at, link);
                check_start_agent(&mut p, &at, agent, context.as_deref(), message, world);
                check_one_run(&mut p, &at, link, def, trigger);
            }
        }
    }

    check_graph(&mut p, def);
    p.0
}

const MAX_REFUSAL_CHARS: usize = 500;

/// A `refuse_move` block is asked inside the move itself, so it takes nothing
/// that would wait, ask or follow, and only fields a move has.
fn check_refusal(p: &mut Problems, at: &str, link: &Link) {
    let LinkAction::RefuseMove { message } = &link.action else {
        return;
    };
    if link.on != MOVING {
        p.add(format!("{at}.on"), format!("a move is refused on {MOVING}"));
    }
    let extra = [
        ("from", link.from.is_some()),
        ("to", link.to.is_some()),
        ("after", link.after.is_some()),
        ("branch", link.branch.is_some()),
        ("requires_confirmation", link.requires_confirmation),
        ("round_limit", link.round_limit.is_some()),
        ("settle_seconds", link.settle_seconds.is_some()),
    ];
    for (field, set) in extra {
        if set {
            p.add(
                format!("{at}.{field}"),
                "a block that refuses a move takes only an event, a condition and its message",
            );
        }
    }
    p.text(
        format!("{at}.action.message"),
        message,
        1,
        MAX_REFUSAL_CHARS,
    );
    if let Some(name) = crate::automations::field_no_move_has(&link.condition) {
        p.add(
            format!("{at}.condition"),
            format!("a move has no {name}: use the card's fields, from_*, to_* or actor_id"),
        );
    }
}

/// A `require_tests` block says what one validation rule says, and nothing a
/// rule cannot: a condition or a wait would let fewer checks run.
fn check_requirement(p: &mut Problems, at: &str, link: &Link, world: &World) {
    let LinkAction::RequireTests {
        definitions,
        replace,
        postpone_to,
        area,
        issue,
    } = &link.action
    else {
        return;
    };
    let trigger = workflow_checks::trigger_of(&link.on);
    if trigger.is_none() {
        let events = workflow_checks::EVENTS.map(|(name, _)| name);
        p.add(
            format!("{at}.on"),
            format!("required tests are due on one of {}", events.join(", ")),
        );
    }
    let extra = [
        ("from", link.from.is_some()),
        ("to", link.to.is_some()),
        ("after", link.after.is_some()),
        ("branch", link.branch.is_some()),
        (
            "condition",
            link.condition.as_object().is_none_or(|c| !c.is_empty()),
        ),
        ("requires_confirmation", link.requires_confirmation),
        ("round_limit", link.round_limit.is_some()),
        ("settle_seconds", link.settle_seconds.is_some()),
    ];
    for (field, set) in extra {
        if set {
            p.add(
                format!("{at}.{field}"),
                "a block that requires tests takes only an event and its action",
            );
        }
    }
    if definitions.is_empty() && (!replace || postpone_to.is_some()) {
        p.add(
            format!("{at}.action.definitions"),
            "name a test definition, or replace with nothing to switch the event off",
        );
    }
    if definitions.len() > MAX_LINKS {
        p.add(
            format!("{at}.action.definitions"),
            format!("at most {MAX_LINKS} definitions"),
        );
    }
    for name in definitions {
        if !world.tests.contains(&name.trim().to_ascii_lowercase()) {
            p.add(
                format!("{at}.action.definitions"),
                format!(
                    "there is no test definition named {name:?} in project {}",
                    world.project
                ),
            );
        }
    }
    if let (Some(from), Some(to)) = (trigger, postpone_to)
        && (*to <= from || matches!(to, Trigger::Manual | Trigger::Workflow))
    {
        p.add(
            format!("{at}.action.postpone_to"),
            "must be a later trigger: revision, task_completion, initiative_completion",
        );
    }
    if let Some(area) = area {
        if let Err(why) = crate::areas::normalize(area) {
            p.add(format!("{at}.action.area"), why);
        }
        if issue.is_some() {
            p.add(
                format!("{at}.action.issue"),
                "give an area or a task, not both",
            );
        }
    }
    if issue.is_some_and(|number| number < 1) {
        p.add(format!("{at}.action.issue"), "card numbers start at 1");
    }
}

/// Whether following a link with this action starts an agent's run: by itself,
/// or by assigning or mentioning an agent.
fn starts_run(action: &LinkAction, world: &World) -> bool {
    let names: Vec<&str> = world.agents.keys().map(String::as_str).collect();
    let mentions = |text: &str| !crate::comments::mention_ranges(text, &names).is_empty();
    match action {
        LinkAction::StartNode
        | LinkAction::Delegate
        | LinkAction::StartAgent { .. }
        | LinkAction::AskTeam { .. } => true,
        LinkAction::Assign {
            assignee_id: Some(id),
        } => world.agents.values().any(|a| a.user_id == *id),
        LinkAction::Comment { text } => mentions(text),
        LinkAction::CreateCard { description, .. } => mentions(description),
        _ => false,
    }
}

/// The agent and context of a `start_agent` block must exist, as a node's must.
fn check_start_agent(
    p: &mut Problems,
    at: &str,
    name: &str,
    context: Option<&str>,
    message: &str,
    world: &World,
) {
    p.text(
        format!("{at}.action.message"),
        message,
        0,
        MAX_MESSAGE_CHARS,
    );
    if let Err(err) = crate::prompt::check_template("message", message) {
        p.add(format!("{at}.action.message"), err.to_string());
    }
    if name == CARD_TEAM {
        if context.is_some() {
            p.add(
                format!("{at}.action.context"),
                "the card's team chooses its own context; remove this one",
            );
        }
        return;
    }
    let Some(agent) = world.agents.get(&name.to_lowercase()) else {
        p.add(
            format!("{at}.action.agent"),
            format!("unknown agent {name:?}"),
        );
        return;
    };
    if !agent.projects.contains(&world.project) {
        p.add(
            format!("{at}.action.agent"),
            format!(
                "agent {name} is not registered for project {}",
                world.project
            ),
        );
    }
    let Some(context) = context else {
        return;
    };
    p.text(format!("{at}.action.context"), context, 1, 100);
    match agent.contexts.get(&context.trim().to_lowercase()) {
        Some(true) => {}
        Some(false) => p.add(
            format!("{at}.action.context"),
            format!("context {context:?} is archived"),
        ),
        None if agent.single_context && agent.contexts.values().any(|active| *active) => p.add(
            format!("{at}.action.context"),
            format!("agent {name} keeps a single context and already has another"),
        ),
        // Made on first use, as for an automation rule.
        None => {}
    }
}

/// What holds for a block that starts a run of its own.
fn check_one_run(p: &mut Problems, at: &str, link: &Link, def: &Definition, trigger: &str) {
    if trigger.starts_with("run.")
        && head_of(def, link)
            .and_then(|h| h.round_limit)
            .or(def.round_limit)
            .is_none()
    {
        p.add(
            format!("{at}.round_limit"),
            "a cycle without a round limit: this block starts a run whenever any run ends",
        );
    }
    if starts_agent_before(def, link) {
        p.add(
            format!("{at}.action"),
            "a card has one active run: blocks applied together start one agent",
        );
    }
}

/// Whether a block applied together with `link`, earlier in the chain, starts
/// an agent too.
fn starts_agent_before(def: &Definition, link: &Link) -> bool {
    let mut at = link;
    for _ in 0..def.links.len() {
        if !at.joined() {
            return false;
        }
        let Some(before) = def.links.iter().find(|l| Some(&l.key) == at.after.as_ref()) else {
            return false;
        };
        if matches!(
            before.action,
            LinkAction::StartAgent { .. } | LinkAction::AskTeam { .. }
        ) {
            return true;
        }
        at = before;
    }
    false
}

fn check_block_only(p: &mut Problems, at: &str, link: &Link) {
    if !link.is_block() {
        p.add(
            format!("{at}.action"),
            "only an action block (a link with no `from` and no `to`) can do this",
        );
    }
}

/// The first link of the chain `link` is on; `None` when `after` leads nowhere
/// or round in a circle.
fn head_of<'a>(def: &'a Definition, link: &'a Link) -> Option<&'a Link> {
    let mut at = link;
    for _ in 0..=def.links.len() {
        let Some(key) = &at.after else {
            return Some(at);
        };
        at = def.links.iter().find(|l| &l.key == key)?;
    }
    None
}

fn check_after(p: &mut Problems, at: &str, link: &Link, def: &Definition) {
    let Some(after) = &link.after else {
        return;
    };
    if !link.is_block() {
        p.add(
            format!("{at}.after"),
            "only an action block (no `from`, no `to`, a board action) can follow a block",
        );
    }
    if !link.on.is_empty() {
        p.add(
            format!("{at}.on"),
            "a block after another takes no event: it follows the block in `after`",
        );
    }
    if link.condition.as_object().is_none_or(|c| !c.is_empty()) {
        p.add(
            format!("{at}.condition"),
            "a block after another takes no condition: set it on the first block",
        );
    }
    if !def
        .links
        .iter()
        .any(|l| &l.key == after && l.is_block() && !l.declares())
    {
        p.add(
            format!("{at}.after"),
            format!("{after:?} is not an action block of this workflow"),
        );
        return;
    }
    let tests = def
        .links
        .iter()
        .any(|l| &l.key == after && matches!(l.action, LinkAction::RunTest { .. }));
    if tests && link.branch.is_none() {
        p.add(
            format!("{at}.branch"),
            format!("{after:?} runs a test: say which end to follow, \"pass\" or \"fail\""),
        );
    } else if !tests && link.branch.is_some() {
        p.add(
            format!("{at}.branch"),
            format!("{after:?} runs no test, so it has no branches"),
        );
    }
    let siblings = def
        .links
        .iter()
        .filter(|l| l.after.as_ref() == Some(after) && l.branch == link.branch);
    if siblings
        .take_while(|l| !std::ptr::eq(*l, link))
        .next()
        .is_some()
    {
        p.add(
            format!("{at}.after"),
            format!("another block already follows {after:?}"),
        );
    }
    if link.joined() && link.round_limit.is_some() {
        p.add(
            format!("{at}.round_limit"),
            "this block is applied with the one before it: set the limit on the first",
        );
    }
    let Some(head) = head_of(def, link) else {
        p.add(
            format!("{at}.after"),
            "these blocks follow each other in a circle",
        );
        return;
    };
    // The first card made reopens the initiative, so nothing may come later,
    // and there is no card to do anything else to.
    if head.on == crate::initiatives::COMPLETED_KIND {
        // The first block makes a card, and those after it can act on it.
        if matches!(link.action, LinkAction::SendWebhook { .. }) {
            p.add(
                format!("{at}.action"),
                "a webhook cannot be sent after a completed initiative",
            );
        }
        if !link.joined() && link.branch.is_none() {
            p.add(
                format!("{at}.after"),
                "blocks on a completed initiative cannot wait or ask for confirmation",
            );
        }
    }
}

/// The loops a block and those after it could make that are certain from the
/// definition alone, as for an automation rule. The others end at the round
/// limit.
fn check_block(p: &mut Problems, at: &str, link: &Link, def: &Definition, world: &World) {
    if link.condition.as_object().is_none_or(|c| !c.is_empty()) {
        return;
    }
    let chain = def.tree(&link.key);
    if chain
        .iter()
        .any(|l| l.action.writes() == Some(link.on.as_str()))
    {
        p.add(
            format!("{at}.condition"),
            format!(
                "this block would trigger itself: it reacts to every {} and writes one; add a \
                 condition that stops it",
                link.on
            ),
        );
    }
    if link.on.starts_with("run.")
        && link.round_limit.or(def.round_limit).is_none()
        && chain.iter().any(|l| starts_run(&l.action, world))
    {
        p.add(
            format!("{at}.round_limit"),
            "a cycle without a round limit: this block starts a run whenever any run ends",
        );
    }
}

/// A link on [`idea_planner::TRIGGER`] starts a planner and does nothing else.
fn check_planner_link(p: &mut Problems, at: &str, link: &Link, def: &Definition) {
    if link.from.is_some() || link.action != LinkAction::StartNode {
        p.add(
            format!("{at}.on"),
            "a link on an approved idea has no `from` and its action is start_node",
        );
    }
    if link.condition.as_object().is_some_and(|c| !c.is_empty()) {
        p.add(
            format!("{at}.condition"),
            "a link on an approved idea takes no condition",
        );
    }
    let to = def.nodes.iter().find(|n| Some(&n.key) == link.to.as_ref());
    if let Some(node) = to
        && (!node.rights.iter().any(|r| r == idea_planner::RIGHT)
            || node.batch.mode != BatchMode::None
            || node.context.is_some())
    {
        p.add(
            format!("{at}.to"),
            "a planner node has the right \"plan_ideas\", does not batch and names no context: \
             each idea has its own",
        );
    }
}

/// A completed initiative has no card, so a link on it makes one: no `from`
/// (no node's work ended there), `create_card` as its only action, a `to`
/// node for the card unless it is a block, and no condition on a card's fields.
fn check_completion_link(p: &mut Problems, at: &str, link: &Link, as_rule: bool) {
    if link.from.is_some() {
        p.add(
            format!("{at}.from"),
            "a link on a completed initiative has no `from`: no node's work ended there",
        );
    }
    if !matches!(link.action, LinkAction::CreateCard { .. }) {
        p.add(
            format!("{at}.action"),
            "a link on a completed initiative has no card yet: its action is create_card",
        );
    }
    // A rule may name one: the comparison is then false.
    if !as_rule && let Some(field) = crate::automations::card_field_in(&link.condition) {
        p.add(
            format!("{at}.condition"),
            format!(
                "a completed initiative has no card, so the condition cannot use {field}; \
                 payload.title, payload.marked and payload.cards can be compared"
            ),
        );
    }
}

fn check_node(p: &mut Problems, at: &str, node: &Node, def: &Definition, world: &World) {
    p.text(format!("{at}.role"), &node.role, 1, MAX_NAME_CHARS);
    p.text(format!("{at}.message"), &node.message, 0, MAX_MESSAGE_CHARS);
    if let Err(err) = crate::prompt::check_template("message", &node.message) {
        p.add(format!("{at}.message"), err.to_string());
    }

    let batch = &node.batch;
    p.range(&format!("{at}.batch.count"), batch.count, MAX_CAP);
    p.range(
        &format!("{at}.batch.window_seconds"),
        batch.window_seconds,
        MAX_WINDOW_SECONDS,
    );
    p.range(&format!("{at}.batch.cap"), batch.cap, MAX_BATCH_CAP);
    if batch.mode != BatchMode::None
        && batch
            .count
            .is_some_and(|count| count > batch.cap.unwrap_or(MAX_BATCH_CAP))
    {
        p.add(
            format!("{at}.batch.count"),
            "a count above the cap is never reached",
        );
    }
    if batch.mode == BatchMode::Count && batch.count.is_none() {
        p.add(format!("{at}.batch.count"), "count batching needs a count");
    }
    if batch.mode == BatchMode::Window && batch.window_seconds.is_none() {
        p.add(
            format!("{at}.batch.window_seconds"),
            "window batching needs window_seconds",
        );
    }
    if let Some(key) = &batch.failed_link
        && !def
            .links
            .iter()
            .any(|l| &l.key == key && l.from.as_ref() == Some(&node.key))
    {
        p.add(
            format!("{at}.batch.failed_link"),
            format!("{key:?} is not a link from this node"),
        );
    }

    for label in &node.scope.labels {
        if !world.labels.contains(label) {
            p.add(
                format!("{at}.scope.labels"),
                format!("{label} is not a label of project {}", world.project),
            );
        }
    }
    if node.scope.labels.len() > MAX_SCOPE
        || node.scope.projects.len() > MAX_SCOPE
        || node.scope.cards.len() > MAX_SCOPE
    {
        p.add(
            format!("{at}.scope"),
            format!("at most {MAX_SCOPE} entries per list"),
        );
    }
    if node.scope.cards.iter().any(|n| *n < 1) {
        p.add(format!("{at}.scope.cards"), "card numbers start at 1");
    }
    if node.rights.iter().collect::<BTreeSet<_>>().len() != node.rights.len() {
        p.add(format!("{at}.rights"), "a right is listed twice");
    }
    for right in &node.rights {
        if !RIGHTS.contains(&right.as_str()) {
            p.add(
                format!("{at}.rights"),
                format!(
                    "unknown right {right:?}; the rights are {}",
                    RIGHTS.join(", ")
                ),
            );
        }
    }

    let Some(agent) = world.agents.get(&node.agent.to_lowercase()) else {
        p.add(
            format!("{at}.agent"),
            format!("unknown agent {:?}", node.agent),
        );
        return;
    };
    if !agent.projects.contains(&world.project) {
        p.add(
            format!("{at}.agent"),
            format!(
                "agent {} is not registered for project {}",
                node.agent, world.project
            ),
        );
    }
    for right in &node.rights {
        let own = match right.as_str() {
            "manage_contexts" => agent.manage_contexts,
            "manage_automations" => agent.manage_automations,
            "manage_workflows" => agent.manage_workflows,
            _ => true,
        };
        if !own {
            p.add(
                format!("{at}.rights"),
                format!("{right} is wider than the rights of agent {}", node.agent),
            );
        }
    }
    for project in &node.scope.projects {
        if !agent.projects.contains(project) {
            p.add(
                format!("{at}.scope.projects"),
                format!(
                    "project {project} is wider than the projects of agent {}",
                    node.agent
                ),
            );
        }
    }
    let Some(context) = &node.context else {
        return;
    };
    p.text(format!("{at}.context"), context, 1, 100);
    match agent.contexts.get(&context.trim().to_lowercase()) {
        Some(true) => {}
        Some(false) => p.add(
            format!("{at}.context"),
            format!("context {context:?} is archived"),
        ),
        None if !node.create_context => p.add(
            format!("{at}.context"),
            format!(
                "unknown context {context:?} of agent {}; set create_context to have it made \
                 on first use",
                node.agent
            ),
        ),
        None if agent.single_context && agent.contexts.values().any(|active| *active) => p.add(
            format!("{at}.context"),
            format!(
                "agent {} keeps a single context and already has another",
                node.agent
            ),
        ),
        None => {}
    }
}

/// The node that checks the plan stands apart from the links, and may not
/// change what it checks.
fn check_validator(p: &mut Problems, def: &Definition) {
    let mut found = false;
    for (i, node) in def.nodes.iter().enumerate().filter(|(_, n)| n.validator) {
        let at = format!("nodes[{i}]");
        if std::mem::replace(&mut found, true) {
            p.add(
                format!("{at}.validator"),
                "only one node may check the plan",
            );
        }
        if def.plan_label.is_none() {
            p.add(
                format!("{at}.validator"),
                "a validator needs a plan: set plan_label and plan_document",
            );
        }
        if node.rights.iter().any(|r| r != "read" && r != "comment") {
            p.add(
                format!("{at}.rights"),
                "a validator may only have \"read\" and \"comment\"",
            );
        }
        if node.batch.mode != BatchMode::None {
            p.add(format!("{at}.batch"), "a validator does not batch");
        }
        for (j, link) in def.links.iter().enumerate() {
            for (side, end) in [("from", &link.from), ("to", &link.to)] {
                if end.as_ref() == Some(&node.key) {
                    p.add(
                        format!("links[{j}].{side}"),
                        "no link may lead to or from the validator: the engine runs it",
                    );
                }
            }
        }
    }
}

/// Reachability from events, and cycles that no round limit breaks.
fn check_graph(p: &mut Problems, def: &Definition) {
    let mut reached: BTreeSet<&str> = def
        .links
        .iter()
        .filter(|l| l.from.is_none())
        .filter_map(|l| l.to.as_deref())
        .collect();
    let mut todo: Vec<&str> = reached.iter().copied().collect();
    while let Some(at) = todo.pop() {
        for link in def.links.iter().filter(|l| l.from.as_deref() == Some(at)) {
            if let Some(to) = link.to.as_deref()
                && reached.insert(to)
            {
                todo.push(to);
            }
        }
    }
    for (i, node) in def.nodes.iter().enumerate() {
        if !node.validator && !reached.contains(node.key.as_str()) {
            p.add(
                format!("nodes[{i}]"),
                format!(
                    "no link reaches node {:?}: no chain of links from an event leads to it",
                    node.key
                ),
            );
        }
    }
    if def.round_limit.is_some() {
        return;
    }
    // Every cycle needs a limited link, so what is left after removing the
    // limited ones must have no cycle: a link is on one when its target leads
    // back to its source.
    let open: Vec<(usize, &str, &str)> = def
        .links
        .iter()
        .enumerate()
        .filter(|(_, l)| l.round_limit.is_none())
        .filter_map(|(i, l)| Some((i, l.from.as_deref()?, l.to.as_deref()?)))
        .collect();
    for &(i, from, to) in &open {
        let mut seen = BTreeSet::from([to]);
        let mut todo = vec![to];
        while let Some(at) = todo.pop() {
            for &(_, a, b) in &open {
                if a == at && seen.insert(b) {
                    todo.push(b);
                }
            }
        }
        if seen.contains(from) {
            p.add(
                format!("links[{i}].round_limit"),
                format!(
                    "a cycle without a round limit goes through {from:?} and {to:?}; set \
                     round_limit on a link of it or on the workflow"
                ),
            );
        }
    }
}

fn world_of(conn: &Connection, project: &Project) -> Result<World, StoreError> {
    let mut world = World {
        project: project.key.clone(),
        ..World::default()
    };
    let mut stmt = conn.prepare("SELECT id FROM \"column\" WHERE project_id = ?1")?;
    world.columns = stmt
        .query_map([project.id], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut stmt = conn.prepare("SELECT id FROM label WHERE project_id = ?1")?;
    world.labels = stmt
        .query_map([project.id], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut stmt = conn.prepare("SELECT id FROM document WHERE project_id = ?1")?;
    world.documents = stmt
        .query_map([project.id], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut stmt = conn.prepare("SELECT id FROM issue_type WHERE project_id = ?1")?;
    world.types = stmt
        .query_map([project.id], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut stmt = conn.prepare("SELECT id FROM user")?;
    world.users = stmt
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut stmt = conn.prepare("SELECT name FROM webhook WHERE project_id = ?1")?;
    world.webhooks = stmt
        .query_map([project.id], |r| {
            Ok(r.get::<_, String>(0)?.to_ascii_lowercase())
        })?
        .collect::<Result<_, _>>()?;
    let mut stmt = conn.prepare("SELECT name FROM test_definition WHERE project_id = ?1")?;
    world.tests = stmt
        .query_map([project.id], |r| {
            Ok(r.get::<_, String>(0)?.to_ascii_lowercase())
        })?
        .collect::<Result<_, _>>()?;
    let mut stmt = conn.prepare("SELECT id, user_id FROM agent ORDER BY id")?;
    let ids: Vec<(i64, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut contexts =
        conn.prepare("SELECT name, status FROM agent_context WHERE agent_id = ?1")?;
    for (id, user_id) in ids {
        let agent = crate::agents::agent_config(conn, id)?;
        let mut known = KnownAgent {
            user_id,
            projects: agent.projects,
            single_context: agent.context_mode == "single",
            manage_contexts: agent.manage_contexts,
            manage_automations: agent.manage_automations,
            manage_workflows: agent.manage_workflows,
            contexts: BTreeMap::new(),
        };
        let rows = contexts.query_map([id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (name, status) = row?;
            known
                .contexts
                .insert(name.to_lowercase(), status == "active");
        }
        world.agents.insert(agent.name.to_lowercase(), known);
    }
    Ok(world)
}

fn examine(conn: &Connection, project: &Project, raw: &Value) -> Result<Report, StoreError> {
    let refused = |path: &str, message: String| Report {
        valid: false,
        problems: vec![Problem {
            path: path.into(),
            message,
        }],
        definition: None,
    };
    if raw.to_string().len() > MAX_DEFINITION_BYTES {
        return Ok(refused(
            "",
            format!("the definition is larger than {MAX_DEFINITION_BYTES} bytes"),
        ));
    }
    let mut def: Definition = match serde_json::from_value(raw.clone()) {
        Ok(def) => def,
        Err(err) => return Ok(refused("", err.to_string())),
    };
    def.name = def.name.trim().to_string();
    let problems = validate(&def, &world_of(conn, project)?);
    Ok(Report {
        valid: problems.is_empty(),
        problems,
        definition: Some(def),
    })
}

fn accepted(conn: &Connection, project: &Project, raw: &Value) -> Result<Definition, StoreError> {
    let report = examine(conn, project, raw)?;
    match report.definition {
        Some(def) if report.valid => Ok(def),
        _ => Err(refusal_of(&report.problems)),
    }
}

fn refusal_of(problems: &[Problem]) -> StoreError {
    let list: Vec<String> = problems
        .iter()
        .map(|p| {
            if p.path.is_empty() {
                p.message.clone()
            } else {
                format!("{}: {}", p.path, p.message)
            }
        })
        .collect();
    invalid(format!("the workflow is not valid: {}", list.join("; ")))
}

// ---- permissions ----

pub(crate) fn is_agent(actor: &Principal) -> bool {
    actor.role == Role::Agent
}

fn require_manager(
    conn: &Connection,
    actor: &Principal,
    project: &Project,
) -> Result<(), StoreError> {
    // An extension's permission is checked where the request enters.
    if !is_agent(actor) || crate::extensions::extension_of_user(conn, actor.user_id)?.is_some() {
        return Ok(());
    }
    let allowed: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM agent a JOIN agent_project ap ON ap.agent_id = a.id
                        WHERE a.user_id = ?1 AND a.manage_workflows = 1 AND a.enabled = 1
                          AND ap.project_id = ?2)",
        params![actor.user_id, project.id],
        |r| r.get(0),
    )?;
    if allowed {
        return Ok(());
    }
    Err(Rejection::Forbidden(
        "this agent may not manage workflows: an owner must turn on manage_workflows for it, \
         and the project must be on its list"
            .into(),
    )
    .into())
}

pub(crate) fn managed(
    conn: &Connection,
    actor: &Principal,
    key: &str,
) -> Result<Project, StoreError> {
    let project = get_project(conn, key)?;
    require_manager(conn, actor, &project)?;
    Ok(project)
}

pub(crate) fn person_only(what: &str) -> StoreError {
    Rejection::Forbidden(format!(
        "only a person may {what}: turning a workflow on authorises its agents"
    ))
    .into()
}

/// A workflow that sends to a webhook takes data out of the server, so only the
/// owner may save one.
fn owner_if_sending(actor: &Principal, def: &Definition) -> Result<(), StoreError> {
    let sends = def
        .links
        .iter()
        .any(|l| matches!(l.action, LinkAction::SendWebhook { .. }));
    if sends && !actor.is_owner() {
        return Err(Rejection::Forbidden(
            "only the owner can save a workflow that sends to a webhook".into(),
        )
        .into());
    }
    Ok(())
}

/// A test definition is a command the server executes, so only the owner may
/// save or start a workflow that runs one. An edit is checked against both the
/// workflow as it is and as it would be: the rest of it decides when the
/// command runs.
fn owner_if_testing(actor: &Principal, defs: &[&Definition]) -> Result<(), StoreError> {
    if !actor.is_owner() && defs.iter().any(|d| d.runs_tests()) {
        return Err(Rejection::Forbidden(
            "only the owner can add, change or turn on a workflow that runs a test".into(),
        )
        .into());
    }
    Ok(())
}

/// A rule that refuses moves binds everyone, people included, so only the owner
/// may put one in force or change what is in force. The refusal names the rules
/// at stake, which an edit or turning it off would remove.
fn owner_if_refusing(actor: &Principal, defs: &[&Definition]) -> Result<(), StoreError> {
    if actor.is_owner() {
        return Ok(());
    }
    let rules: Vec<String> = defs
        .iter()
        .flat_map(|d| d.move_rules())
        .map(|(key, message)| format!("\"{key}\" ({message})"))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if rules.is_empty() {
        return Ok(());
    }
    Err(Rejection::Forbidden(format!(
        "only the owner can add, change, turn on, turn off, pause or delete a workflow that \
         refuses moves; its rules: {}",
        rules.join(", ")
    ))
    .into())
}

/// Turning off or deleting a workflow that runs or requires tests drops checks,
/// which only the owner may do with a rule.
fn owner_if_dropping(actor: &Principal, def: &Definition) -> Result<(), StoreError> {
    owner_if_refusing(actor, &[def])?;
    if !actor.is_owner() && def.runs_tests() {
        return Err(Rejection::Forbidden(
            "only the owner can turn off or delete a workflow that runs or requires tests".into(),
        )
        .into());
    }
    Ok(())
}

// ---- reading ----

fn parsed<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, StoreError> {
    Ok(serde_json::from_str(text)?)
}

fn bodies<T: serde::de::DeserializeOwned>(
    conn: &Connection,
    sql: &str,
    id: i64,
) -> Result<Vec<T>, StoreError> {
    let mut stmt = conn.prepare(sql)?;
    let texts: Vec<String> = stmt
        .query_map([id], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    texts.iter().map(|text| parsed(text)).collect()
}

fn load(conn: &Connection, project: &Project, id: i64) -> Result<Workflow, StoreError> {
    let (mut workflow, budget, caps, burst, layout) = conn.query_row(
        "SELECT name, enabled, version, description, round_limit, budget_json, caps_json,
                created_by, updated_by, created, updated, hold_label, plan_document,
                burst_json, plan_label, layout_json, off_reason, from_rule_version
         FROM workflow WHERE id = ?1",
        [id],
        |r| {
            Ok((
                Workflow {
                    id,
                    project: project.key.clone(),
                    enabled: r.get(1)?,
                    version: r.get(2)?,
                    definition: Definition {
                        name: r.get(0)?,
                        description: r.get(3)?,
                        round_limit: r.get(4)?,
                        budget: Budget::default(),
                        caps: Caps::default(),
                        hold_label: r.get(11)?,
                        burst: Burst::default(),
                        plan_document: r.get(12)?,
                        plan_label: r.get(14)?,
                        nodes: Vec::new(),
                        links: Vec::new(),
                    },
                    layout: Default::default(),
                    created_by: r.get(7)?,
                    updated_by: r.get(8)?,
                    created: r.get(9)?,
                    updated: r.get(10)?,
                    off_reason: r.get(16)?,
                    from_rule_version: r.get(17)?,
                    paused: None,
                    plan: None,
                },
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(13)?,
                r.get::<_, String>(15)?,
            ))
        },
    )?;
    workflow.definition.burst = parsed(&burst)?;
    workflow.layout = parsed(&layout)?;
    workflow.paused = conn
        .query_row(
            "SELECT u.name, w.paused_by, w.paused_at, w.pause_reason
             FROM workflow w LEFT JOIN user u ON u.id = w.paused_by
             WHERE w.id = ?1 AND w.paused_at IS NOT NULL",
            [id],
            |r| {
                Ok(Pause {
                    by: r.get(0)?,
                    by_id: r.get(1)?,
                    at: r.get(2)?,
                    reason: r.get(3)?,
                })
            },
        )
        .optional()?;
    workflow.definition.budget = parsed(&budget)?;
    workflow.definition.caps = parsed(&caps)?;
    workflow.definition.nodes = bodies(
        conn,
        "SELECT body_json FROM workflow_node WHERE workflow_id = ?1 ORDER BY position",
        id,
    )?;
    workflow.definition.links = bodies(
        conn,
        "SELECT body_json FROM workflow_link WHERE workflow_id = ?1 ORDER BY position",
        id,
    )?;
    Ok(workflow)
}

fn find(conn: &Connection, project: &Project, name: &str) -> Result<Workflow, StoreError> {
    let id: i64 = conn
        .query_row(
            "SELECT id FROM workflow WHERE project_id = ?1 AND name = ?2 COLLATE NOCASE",
            params![project.id, name],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| not_found("workflow"))?;
    load(conn, project, id)
}

fn all(
    conn: &Connection,
    project: &Project,
    only_enabled: bool,
) -> Result<Vec<Workflow>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT id FROM workflow WHERE project_id = ?1 AND (?2 = 0 OR enabled = 1) ORDER BY id",
    )?;
    let ids: Vec<i64> = stmt
        .query_map(params![project.id, only_enabled], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    ids.into_iter().map(|id| load(conn, project, id)).collect()
}

/// A workflow of the project by id, on or off; `None` once it is deleted.
pub(crate) fn by_id(
    conn: &Connection,
    project_key: &str,
    id: i64,
) -> Result<Option<Workflow>, StoreError> {
    let project = get_project(conn, project_key)?;
    Ok(all(conn, &project, false)?.into_iter().find(|w| w.id == id))
}

pub fn get_workflow(
    conn: &Connection,
    actor: &Principal,
    project_key: &str,
    name: &str,
) -> Result<Workflow, StoreError> {
    let project = managed(conn, actor, project_key)?;
    let mut workflow = find(conn, &project, name)?;
    workflow.plan = crate::workflow_plan::read(conn, project.id, &workflow.definition)?;
    if let Some(plan) = &mut workflow.plan {
        plan.validated = crate::workflow_plan::validated(conn, workflow.id)?;
    }
    Ok(workflow)
}

pub fn list_workflows(
    conn: &Connection,
    actor: &Principal,
    project_key: &str,
) -> Result<Vec<Workflow>, StoreError> {
    let project = managed(conn, actor, project_key)?;
    all(conn, &project, false)
}

/// The workflows that may act: the only way for code that runs them to read
/// them. No permission check; the caller is the server itself.
pub fn enabled_workflows(
    conn: &Connection,
    project_key: &str,
) -> Result<Vec<Workflow>, StoreError> {
    let project = get_project(conn, project_key)?;
    all(conn, &project, true)
}

/// Every workflow of the project, on or off. No permission check: the caller
/// reads only what it may show.
pub(crate) fn every_workflow(
    conn: &Connection,
    project_key: &str,
) -> Result<Vec<Workflow>, StoreError> {
    let project = get_project(conn, project_key)?;
    all(conn, &project, false)
}

/// What is wrong with a stored workflow today: agents, contexts and columns can
/// change after it was saved.
pub(crate) fn problems_now(
    conn: &Connection,
    workflow: &Workflow,
) -> Result<Vec<Problem>, StoreError> {
    let project = get_project(conn, &workflow.project)?;
    let mut world = world_of(conn, &project)?;
    world.unbudgeted = workflow.unbudgeted();
    Ok(validate(&workflow.definition, &world))
}

impl Workflow {
    /// Whether it may run without a budget, as the rule it took over did: until
    /// someone edits it. While it may, its action blocks also act as the rule
    /// did: on what matched whatever the board says by now, with the rule's
    /// loop check in place of round limits, and without caps, pauses of its
    /// own or comments about what was refused.
    pub(crate) fn unbudgeted(&self) -> bool {
        self.from_rule_version == Some(self.version)
    }
}

/// Settles the workflows that were saved before action blocks ran with the
/// engine off. Without `agent_steps` they were not acting, so those that are on
/// are switched off and what their blocks had matched is skipped. Called once
/// by the server, before its engine first looks; repeating it does nothing.
pub fn finish_block_upgrade(
    tx: &Transaction<'_>,
    now: i64,
    agent_steps: bool,
) -> Result<(), StoreError> {
    let listed: Vec<(i64, String)> = {
        let mut stmt = tx.prepare(
            "SELECT u.workflow_id, p.key FROM workflow_block_upgrade u
             JOIN workflow w ON w.id = u.workflow_id
             JOIN project p ON p.id = w.project_id ORDER BY u.workflow_id",
        )?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?
    };
    if !agent_steps {
        for (id, key) in listed {
            let project = get_project(tx, &key)?;
            crate::workflow_engine::skip_pending_blocks(tx, now, id)?;
            if !load(tx, &project, id)?.enabled {
                continue;
            }
            let blocks: Vec<String> = load(tx, &project, id)?
                .definition
                .links
                .iter()
                .filter(|l| l.is_block())
                .map(|l| l.key.clone())
                .collect();
            let reason = format!(
                "Switched off by an upgrade. Action blocks now run with the workflow engine off, \
                 and these did nothing before: {}. Check them, then turn the workflow on again.",
                blocks.join(", ")
            );
            tx.execute(
                "UPDATE workflow SET enabled = 0, off_reason = ?1 WHERE id = ?2",
                params![reason, id],
            )?;
            let mut payload = payload(&load(tx, &project, id)?);
            payload["reason"] = json!(reason);
            emit_as(
                tx,
                now,
                None,
                Some(project.id),
                "workflow",
                id,
                "workflow.disabled",
                &payload,
            )?;
        }
    }
    tx.execute("DELETE FROM workflow_block_upgrade", [])?;
    Ok(())
}

/// Checks a definition and changes nothing.
pub fn check_draft(
    conn: &Connection,
    actor: &Principal,
    project_key: &str,
    draft: Draft,
) -> Result<Report, StoreError> {
    let project = managed(conn, actor, project_key)?;
    examine(conn, &project, &draft.definition)
}

/// The agents a node of the project may name.
pub fn agent_names(
    conn: &Connection,
    actor: &Principal,
    project_key: &str,
) -> Result<Vec<String>, StoreError> {
    let project = managed(conn, actor, project_key)?;
    Ok(world_of(conn, &project)?
        .agents
        .into_iter()
        .filter(|(_, agent)| agent.projects.contains(&project.key))
        .map(|(name, _)| name)
        .collect())
}

// ---- writing ----

fn free_name(
    conn: &Connection,
    project: &Project,
    name: &str,
    except: i64,
) -> Result<(), StoreError> {
    let taken: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM workflow
                        WHERE project_id = ?1 AND name = ?2 COLLATE NOCASE AND id != ?3)",
        params![project.id, name, except],
        |r| r.get(0),
    )?;
    if taken {
        return Err(conflict(format!(
            "project {} already has a workflow named {name}",
            project.key
        )));
    }
    Ok(())
}

fn write_parts(tx: &Transaction<'_>, id: i64, def: &Definition) -> Result<(), StoreError> {
    tx.execute("DELETE FROM workflow_node WHERE workflow_id = ?1", [id])?;
    tx.execute("DELETE FROM workflow_link WHERE workflow_id = ?1", [id])?;
    for (position, node) in (0_i64..).zip(&def.nodes) {
        tx.execute(
            "INSERT INTO workflow_node (workflow_id, position, node_key, agent_name, body_json)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                id,
                position,
                node.key,
                node.agent,
                serde_json::to_string(node)?
            ],
        )?;
    }
    for (position, link) in (0_i64..).zip(&def.links) {
        tx.execute(
            "INSERT INTO workflow_link (workflow_id, position, link_key, trigger_kind, body_json)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                id,
                position,
                link.key,
                link.on,
                serde_json::to_string(link)?
            ],
        )?;
    }
    crate::failpoints::hit(crate::failpoints::Point::WorkflowMidWrite);
    Ok(())
}

fn emit(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
    workflow: &Workflow,
    kind: &str,
) -> Result<(), StoreError> {
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        Some(project.id),
        "workflow",
        workflow.id,
        kind,
        &payload(workflow),
    )?;
    Ok(())
}

/// What the events about a workflow as a whole carry.
fn payload(workflow: &Workflow) -> Value {
    let def = &workflow.definition;
    let nodes: Vec<Value> = def
        .nodes
        .iter()
        .map(|n| {
            json!({
                "key": n.key,
                "agent": n.agent,
                "rights": n.rights,
                "message_chars": n.message.chars().count(),
            })
        })
        .collect();
    json!({
        "name": def.name,
        "enabled": workflow.enabled,
        "version": workflow.version,
        "nodes": nodes,
        "links": def.links.len(),
    })
}

/// Saves a new workflow, disabled, at version 1.
pub fn create_workflow(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    draft: Draft,
) -> Result<Workflow, StoreError> {
    let project = managed(tx, actor, project_key)?;
    let def = accepted(tx, &project, &draft.definition)?;
    owner_if_sending(actor, &def)?;
    owner_if_testing(actor, &[&def])?;
    owner_if_refusing(actor, &[&def])?;
    free_name(tx, &project, &def.name, 0)?;
    tx.execute(
        "INSERT INTO workflow (project_id, name, description, round_limit, budget_json,
                               caps_json, created_by, updated_by, created, updated, hold_label,
                               burst_json, plan_document, plan_label)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?8, ?9, ?10, ?11, ?12)",
        params![
            project.id,
            def.name,
            def.description,
            def.round_limit,
            serde_json::to_string(&def.budget)?,
            serde_json::to_string(&def.caps)?,
            actor.user_id,
            now,
            def.hold_label,
            serde_json::to_string(&def.burst)?,
            def.plan_document,
            def.plan_label
        ],
    )?;
    let id = tx.last_insert_rowid();
    write_parts(tx, id, &def)?;
    let workflow = load(tx, &project, id)?;
    emit(tx, now, actor, &project, &workflow, "workflow.created")?;
    Ok(workflow)
}

/// Replaces the definition and raises the version. Refused when `version` is
/// not the current one; an edit that changes nothing writes nothing.
pub fn update_workflow(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    name: &str,
    edit: Edit,
) -> Result<Workflow, StoreError> {
    let project = managed(tx, actor, project_key)?;
    let current = find(tx, &project, name)?;
    rule_view::guard(tx, actor, &project, current.id)?;
    if current.enabled && is_agent(actor) {
        return Err(person_only("edit a workflow that is on"));
    }
    if edit.version != current.version {
        return Err(conflict(format!(
            "the workflow is at version {}, this edit started from version {}; read it again",
            current.version, edit.version
        )));
    }
    // A save that changes nothing must not ask an unbudgeted workflow for a
    // budget.
    if current.unbudgeted()
        && serde_json::from_value::<Definition>(edit.definition.clone())
            .is_ok_and(|d| d == current.definition)
    {
        return Ok(current);
    }
    let def = accepted(tx, &project, &edit.definition)?;
    if def == current.definition {
        return Ok(current);
    }
    owner_if_sending(actor, &def)?;
    owner_if_testing(actor, &[&current.definition, &def])?;
    owner_if_refusing(actor, &[&current.definition, &def])?;
    free_name(tx, &project, &def.name, current.id)?;
    tx.execute(
        "UPDATE workflow SET name = ?1, description = ?2, round_limit = ?3, budget_json = ?4,
                             caps_json = ?5, version = version + 1, updated_by = ?6,
                             updated = ?7, hold_label = ?9, burst_json = ?10,
                             plan_document = ?11, plan_label = ?12, tests_apart = 0
         WHERE id = ?8",
        params![
            def.name,
            def.description,
            def.round_limit,
            serde_json::to_string(&def.budget)?,
            serde_json::to_string(&def.caps)?,
            actor.user_id,
            now,
            current.id,
            def.hold_label,
            serde_json::to_string(&def.burst)?,
            def.plan_document,
            def.plan_label
        ],
    )?;
    write_parts(tx, current.id, &def)?;
    if current.enabled && def.requires_tests() {
        crate::validation_triggers::register_consumer(tx, now)?;
    }
    if !is_agent(actor) {
        crate::workflow_engine::resolve_markers(tx, current.id)?;
    }
    let workflow = load(tx, &project, current.id)?;
    let mut said = payload(&workflow);
    let kept = workflow.definition.move_rules();
    let removed: Vec<&str> = current
        .definition
        .move_rules()
        .into_iter()
        .filter(|rule| !kept.contains(rule))
        .map(|(key, _)| key)
        .collect();
    if !removed.is_empty() {
        said["removed_move_rules"] = json!(removed);
    }
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        Some(project.id),
        "workflow",
        workflow.id,
        "workflow.updated",
        &said,
    )?;
    Ok(workflow)
}

/// Writes the new name of a webhook into every block of the project that names
/// it, on or off, in the transaction of the rename. No permission check: the
/// caller may rename webhooks, and nothing else of a workflow changes. The
/// version rises, so an edit started before the rename cannot put the old name
/// back.
pub(crate) fn rename_webhook(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
    old: &str,
    new: &str,
) -> Result<(), StoreError> {
    for current in all(tx, project, false)? {
        let changed = tx.execute(
            "UPDATE workflow_link SET body_json = json_set(body_json, '$.action.webhook', ?1)
             WHERE workflow_id = ?2
               AND json_extract(body_json, '$.action.kind') = 'send_webhook'
               AND json_extract(body_json, '$.action.webhook') = ?3 COLLATE NOCASE",
            params![new, current.id, old],
        )?;
        if changed > 0 {
            renamed(tx, now, actor, project, &current)?;
        }
    }
    crate::workflow_engine::rename_webhook(tx, project.id, old, new)
}

/// Whether a workflow of the project, on or off, runs the definition `name`.
pub(crate) fn names_test(
    conn: &Connection,
    project_id: i64,
    name: &str,
) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT w.name FROM workflow_link l JOIN workflow w ON w.id = l.workflow_id
             WHERE w.project_id = ?1
               AND (json_extract(l.body_json, '$.action.kind') = 'run_test'
                    AND json_extract(l.body_json, '$.action.definition') = ?2 COLLATE NOCASE
                 OR json_extract(l.body_json, '$.action.kind') = 'require_tests'
                    AND EXISTS (SELECT 1 FROM json_each(l.body_json, '$.action.definitions') d
                                WHERE d.value = ?2 COLLATE NOCASE))
             ORDER BY w.name LIMIT 1",
            params![project_id, name],
            |r| r.get(0),
        )
        .optional()?)
}

/// As [`rename_webhook`], for a test definition the owner renamed.
pub(crate) fn rename_test(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
    old: &str,
    new: &str,
) -> Result<(), StoreError> {
    for current in all(tx, project, false)? {
        let changed = tx.execute(
            "UPDATE workflow_link SET body_json = json_set(body_json, '$.action.definition', ?1)
             WHERE workflow_id = ?2
               AND json_extract(body_json, '$.action.kind') = 'run_test'
               AND json_extract(body_json, '$.action.definition') = ?3 COLLATE NOCASE",
            params![new, current.id, old],
        )?;
        let listed = tx.execute(
            "UPDATE workflow_link SET body_json = json_set(body_json, '$.action.definitions',
                 json((SELECT json_group_array(
                           CASE WHEN value = ?3 COLLATE NOCASE THEN ?1 ELSE value END)
                       FROM json_each(body_json, '$.action.definitions'))))
             WHERE workflow_id = ?2
               AND json_extract(body_json, '$.action.kind') = 'require_tests'
               AND EXISTS (SELECT 1 FROM json_each(body_json, '$.action.definitions')
                           WHERE value = ?3 COLLATE NOCASE)",
            params![new, current.id, old],
        )?;
        if changed + listed > 0 {
            renamed(tx, now, actor, project, &current)?;
        }
    }
    crate::workflow_engine::rename_test(tx, project.id, old, new)
}

/// The new version of a workflow a rename wrote into.
fn renamed(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
    current: &Workflow,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE workflow SET version = version + 1, updated_by = ?1, updated = ?2
         WHERE id = ?3",
        params![actor.user_id, now, current.id],
    )?;
    // Not an edit made here, as an update from a template counts them.
    tx.execute(
        "UPDATE workflow_template_origin SET workflow_version = ?1
         WHERE workflow_id = ?2 AND workflow_version = ?3",
        params![current.version + 1, current.id, current.version],
    )?;
    let workflow = load(tx, project, current.id)?;
    emit(tx, now, actor, project, &workflow, "workflow.updated")
}

/// Turns a workflow on or off; the version stays. No change, no event. Turning
/// it on checks it again: agents and columns may have changed since it was saved.
pub fn set_enabled(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    name: &str,
    enabled: bool,
) -> Result<Workflow, StoreError> {
    let project = managed(tx, actor, project_key)?;
    if enabled && is_agent(actor) {
        return Err(person_only("turn a workflow on"));
    }
    let current = find(tx, &project, name)?;
    rule_view::guard(tx, actor, &project, current.id)?;
    if current.enabled == enabled {
        return Ok(current);
    }
    if !enabled {
        owner_if_dropping(actor, &current.definition)?;
    }
    if enabled {
        owner_if_testing(actor, &[&current.definition])?;
        owner_if_refusing(actor, &[&current.definition])?;
        let problems = problems_now(tx, &current)?;
        if !problems.is_empty() {
            return Err(refusal_of(&problems));
        }
    }
    tx.execute(
        "UPDATE workflow SET enabled = ?1, updated_by = ?2, updated = ?3, off_reason = ''
         WHERE id = ?4",
        params![enabled, actor.user_id, now, current.id],
    )?;
    if enabled && current.definition.requires_tests() {
        crate::validation_triggers::register_consumer(tx, now)?;
    }
    if enabled {
        // The engine never replays history to a workflow.
        tx.execute(
            "UPDATE workflow SET since_event = ?1 WHERE id = ?2",
            params![crate::events::latest_event_id(tx)?, current.id],
        )?;
    }
    let workflow = load(tx, &project, current.id)?;
    let kind = if enabled {
        "workflow.enabled"
    } else {
        "workflow.disabled"
    };
    let mut said = payload(&workflow);
    if !enabled {
        say_removed(&mut said, &workflow.definition);
    }
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        Some(project.id),
        "workflow",
        workflow.id,
        kind,
        &said,
    )?;
    let plans_ideas = workflow
        .definition
        .links
        .iter()
        .any(|l| crate::idea_planner::is_trigger(&l.on));
    if enabled && plans_ideas {
        // After `since_event`, so this workflow sees them.
        crate::idea_planner::request_waiting(tx, now, actor, &project)?;
    }
    Ok(workflow)
}

pub fn delete_workflow(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    name: &str,
) -> Result<(), StoreError> {
    let project = managed(tx, actor, project_key)?;
    let current = find(tx, &project, name)?;
    rule_view::guard(tx, actor, &project, current.id)?;
    if current.enabled && is_agent(actor) {
        return Err(person_only("delete a workflow that is on"));
    }
    owner_if_dropping(actor, &current.definition)?;
    if current.paused.is_some() {
        // Deleting would let the runs it holds start.
        return Err(conflict("the workflow is paused; resume it first"));
    }
    crate::workflow_engine::resolve_markers(tx, current.id)?;
    tx.execute("DELETE FROM workflow WHERE id = ?1", [current.id])?;
    let mut said = payload(&current);
    if current.enabled {
        say_removed(&mut said, &current.definition);
    }
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        Some(project.id),
        "workflow",
        current.id,
        "workflow.deleted",
        &said,
    )?;
    Ok(())
}

/// Names in an event the rules about moves which stop applying.
fn say_removed(said: &mut Value, def: &Definition) {
    let removed: Vec<&str> = def.move_rules().into_iter().map(|(key, _)| key).collect();
    if !removed.is_empty() {
        said["removed_move_rules"] = json!(removed);
    }
}

// ---- pausing ----

const REASON_CHARS: usize = 500;

fn runs_in(conn: &Connection, id: i64, statuses: &str) -> Result<Vec<i64>, StoreError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT id FROM run WHERE workflow_id = ?1 AND status IN ({statuses}) ORDER BY id"
    ))?;
    let ids = stmt
        .query_map([id], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(ids)
}

/// Pauses a workflow that is on: until [`resume`] it starts no run and creates
/// or moves no card, while its events are still collected. Runs that are going
/// finish, unless `stop_runs` cancels them. A paused workflow stays as it was
/// paused: no change, no event (`stop_runs` still applies), except that a person
/// pausing over an agent's pause makes it theirs. Allowed for whoever may manage
/// the workflow, an agent included.
pub fn pause(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    name: &str,
    request: PauseRequest,
) -> Result<Paused, StoreError> {
    let project = managed(tx, actor, project_key)?;
    let current = find(tx, &project, name)?;
    rule_view::guard(tx, actor, &project, current.id)?;
    let reason = crate::runs::redact_keys(request.reason.trim());
    if reason.is_empty() || reason.chars().count() > REASON_CHARS {
        return Err(invalid(format!(
            "a pause needs a reason of at most {REASON_CHARS} characters"
        )));
    }
    if request.stop_runs && is_agent(actor) {
        return Err(Rejection::Forbidden("only a person may cancel runs".into()).into());
    }
    // A pause holds test steps, though not the tests a workflow requires.
    let steps = &current.definition.links;
    if !actor.is_owner()
        && steps
            .iter()
            .any(|l| matches!(l.action, LinkAction::RunTest { .. }))
    {
        return Err(Rejection::Forbidden(
            "only the owner can pause a workflow that runs a test".into(),
        )
        .into());
    }
    owner_if_refusing(actor, &[&current.definition])?;
    if !current.enabled {
        return Err(conflict("the workflow is off"));
    }
    let newly = current.paused.is_none()
        || (!is_agent(actor) && !crate::workflow_auto_pause::kept_for_people(tx, current.id)?);
    if newly {
        // A pause taken over still holds everything since it began.
        tx.execute(
            "UPDATE workflow
             SET paused_at = ?1, paused_by = ?2, pause_reason = ?3,
                 paused_after = CASE WHEN paused_at IS NULL THEN ?4 ELSE paused_after END
             WHERE id = ?5",
            params![
                now,
                actor.user_id,
                reason,
                crate::events::latest_event_id(tx)?,
                current.id
            ],
        )?;
    }
    let mut stopped_runs = Vec::new();
    if request.stop_runs {
        for run in runs_in(tx, current.id, "'starting', 'running'")? {
            let outcome = crate::runs::Outcome::new(crate::runs::RunStatus::Canceled);
            if crate::runs::finish_run(tx, now, Some(actor.user_id), run, outcome)? {
                stopped_runs.push(run);
            }
        }
    }
    if newly || !stopped_runs.is_empty() {
        emit_as(
            tx,
            now,
            Some(actor.user_id),
            Some(project.id),
            "workflow",
            current.id,
            "workflow.paused",
            &json!({
                "name": current.definition.name,
                "reason": reason,
                "stopped_runs": stopped_runs,
            }),
        )?;
    }
    Ok(Paused {
        workflow: load(tx, &project, current.id)?,
        stopped_runs,
    })
}

/// Ends a pause and says what was held. Allowed for whoever may manage the
/// workflow; an agent only for a pause an agent made. Not paused: no change, no
/// event.
pub fn resume(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    name: &str,
) -> Result<Resumed, StoreError> {
    let project = managed(tx, actor, project_key)?;
    let current = find(tx, &project, name)?;
    rule_view::guard(tx, actor, &project, current.id)?;
    if current.paused.is_none() {
        return Ok(Resumed {
            workflow: current,
            held: Vec::new(),
            held_runs: Vec::new(),
            changes: Vec::new(),
            omitted_changes: 0,
        });
    }
    if is_agent(actor) && crate::workflow_auto_pause::kept_for_people(tx, current.id)? {
        return Err(Rejection::Forbidden(
            "only a person may resume this pause: an agent resumes only a pause an agent made"
                .into(),
        )
        .into());
    }
    owner_if_testing(actor, &[&current.definition])?;
    let after: i64 = tx.query_row(
        "SELECT paused_after FROM workflow WHERE id = ?1",
        [current.id],
        |r| r.get(0),
    )?;
    let changes = crate::workflow_auto_pause::changes_since(
        tx,
        project.id,
        current.definition.plan_document,
        after,
    )?;
    let held = crate::workflow_engine::pending(tx, current.id)?;
    let held_runs = runs_in(tx, current.id, "'queued'")?;
    // Held runs wait in the queue from now, so the pause does not count towards
    // the longest wait.
    tx.execute(
        "UPDATE run SET queued_at = ?1 WHERE workflow_id = ?2 AND status = 'queued'",
        [now, current.id],
    )?;
    // What happened before this, read by the engine or not, pauses nothing.
    tx.execute(
        "UPDATE workflow
         SET paused_at = NULL, paused_by = NULL, pause_reason = '', auto_after = ?1
         WHERE id = ?2",
        [crate::events::latest_event_id(tx)?, current.id],
    )?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        Some(project.id),
        "workflow",
        current.id,
        "workflow.resumed",
        &json!({
            "name": current.definition.name,
            "held": held.iter().map(|h| h.firing.id).collect::<Vec<_>>(),
            "held_runs": held_runs,
        }),
    )?;
    Ok(Resumed {
        workflow: load(tx, &project, current.id)?,
        held,
        held_runs,
        changes: changes.listed,
        omitted_changes: changes.omitted,
    })
}

// ---- the plan ----

/// Records the plan as it is now as validated. Only a person, who names the
/// version they looked at: refused when the plan has changed since. Already
/// validated: no change, no event.
pub fn accept_plan(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    name: &str,
    request: AcceptPlan,
) -> Result<Workflow, StoreError> {
    let project = managed(tx, actor, project_key)?;
    if is_agent(actor) {
        return Err(Rejection::Forbidden("only a person may accept a plan".into()).into());
    }
    let current = get_workflow(tx, actor, project_key, name)?;
    let Some(plan) = &current.plan else {
        return Err(conflict("the workflow names no plan"));
    };
    if request.version != plan.version {
        return Err(conflict(
            "the plan has changed since that version; read it again",
        ));
    }
    if plan
        .validated
        .as_ref()
        .is_some_and(|v| v.version == plan.version)
    {
        return Ok(current);
    }
    tx.execute(
        "UPDATE workflow SET validated_plan = ?1, validated_by = ?2, validated_at = ?3
         WHERE id = ?4",
        params![plan.version, actor.user_id, now, current.id],
    )?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        Some(project.id),
        "workflow",
        current.id,
        "workflow.plan_accepted",
        &json!({
            "name": current.definition.name,
            "plan_version": plan.version,
            "cards": plan.cards,
        }),
    )?;
    get_workflow(tx, actor, project_key, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world() -> World {
        let agent = KnownAgent {
            projects: vec!["TRK".into()],
            contexts: BTreeMap::from([("main".into(), true), ("old".into(), false)]),
            ..KnownAgent::default()
        };
        World {
            project: "TRK".into(),
            agents: BTreeMap::from([
                ("bot".into(), agent),
                ("stranger".into(), KnownAgent::default()),
            ]),
            tests: BTreeSet::from(["unit".into()]),
            columns: BTreeSet::from([1]),
            labels: BTreeSet::from([7]),
            documents: BTreeSet::from([3]),
            types: BTreeSet::from([4]),
            users: BTreeSet::from([5]),
            webhooks: BTreeSet::from(["ci".into()]),
            unbudgeted: false,
        }
    }

    fn base() -> Value {
        json!({
            "name": "build",
            "budget": {"max_runs_per_day": 5},
            "nodes": [
                {"key": "build", "role": "Builder", "agent": "bot", "context": "Main"},
                {"key": "check", "role": "Validator", "agent": "bot"}
            ],
            "links": [
                {"key": "start", "on": "issue.created", "action": {"kind": "start_node"},
                 "to": "build"},
                {"key": "done", "from": "build", "on": "run.finished",
                 "action": {"kind": "start_node"}, "to": "check"}
            ]
        })
    }

    fn problems(change: impl FnOnce(&mut Value)) -> Vec<String> {
        let mut raw = base();
        change(&mut raw);
        let def: Definition = serde_json::from_value(raw).expect("readable definition");
        validate(&def, &world())
            .into_iter()
            .map(|p| format!("{}: {}", p.path, p.message))
            .collect()
    }

    #[track_caller]
    fn refused(path: &str, part: &str, change: impl FnOnce(&mut Value)) {
        let found = problems(change);
        assert!(
            found
                .iter()
                .any(|p| p.starts_with(&format!("{path}: ")) && p.contains(part)),
            "no problem at {path} with {part:?} in {found:?}"
        );
    }

    fn back_link(limit: Option<i64>) -> Value {
        let mut link = json!({"key": "again", "from": "check", "on": "run.finished",
                              "action": {"kind": "start_node"}, "to": "build"});
        if let Some(limit) = limit {
            link["round_limit"] = json!(limit);
        }
        link
    }

    fn push(raw: &mut Value, link: Value) {
        if let Some(links) = raw["links"].as_array_mut() {
            links.push(link);
        }
    }

    #[test]
    fn a_sound_definition_has_no_problem() {
        assert_eq!(problems(|_| {}), Vec::<String>::new());
    }

    #[test]
    fn agents_and_contexts_must_be_known() {
        refused("nodes[0].agent", "unknown agent", |d| {
            d["nodes"][0]["agent"] = json!("nobody");
        });
        refused("nodes[1].agent", "not registered", |d| {
            d["nodes"][1]["agent"] = json!("stranger");
        });
        refused("nodes[0].context", "unknown context", |d| {
            d["nodes"][0]["context"] = json!("new");
        });
        refused("nodes[0].context", "archived", |d| {
            d["nodes"][0]["context"] = json!("old");
        });
        let created = problems(|d| {
            d["nodes"][0]["context"] = json!("new");
            d["nodes"][0]["create_context"] = json!(true);
        });
        assert!(created.is_empty(), "{created:?}");
    }

    #[test]
    fn rights_and_scope_only_narrow() {
        refused("nodes[0].rights", "wider", |d| {
            d["nodes"][0]["rights"] = json!(["read", "manage_workflows"]);
        });
        refused("nodes[0].rights", "unknown right", |d| {
            d["nodes"][0]["rights"] = json!(["admin"]);
        });
        refused("nodes[0].scope.projects", "wider", |d| {
            d["nodes"][0]["scope"] = json!({"projects": ["OTHER"]});
        });
        refused("nodes[0].scope.labels", "not a label", |d| {
            d["nodes"][0]["scope"] = json!({"labels": [8]});
        });
    }

    #[test]
    fn every_node_is_reached_from_an_event() {
        refused("nodes[1]", "no link reaches", |d| {
            d["links"][1]["to"] = json!("build");
            d["links"][1]["round_limit"] = json!(2);
        });
        // A link of its own does not make a node reachable.
        refused("nodes[1]", "no link reaches", |d| {
            d["links"][1]["from"] = json!("check");
            d["links"][1]["round_limit"] = json!(2);
        });
    }

    #[test]
    fn links_must_point_somewhere() {
        refused("links[1].to", "unknown node", |d| {
            d["links"][1]["to"] = json!("gone");
        });
        refused("links[1].from", "unknown node", |d| {
            d["links"][1]["from"] = json!("gone");
        });
        refused("links[0].to", "points nowhere", |d| {
            d["links"][0]["to"] = Value::Null;
        });
        refused("links[0].action.column_id", "not a column", |d| {
            d["links"][0]["action"] = json!({"kind": "move", "column_id": 2});
        });
        refused("links[0].on", "unknown event", |d| {
            d["links"][0]["on"] = json!("never");
        });
        refused("links[0].condition", "field", |d| {
            d["links"][0]["condition"] = json!({"op": "eq", "value": 1});
        });
    }

    #[test]
    fn a_cycle_needs_a_round_limit() {
        refused("links[2].round_limit", "cycle", |d| {
            push(d, back_link(None));
        });
        for limited in [
            problems(|d| push(d, back_link(Some(3)))),
            problems(|d| {
                push(d, back_link(None));
                d["round_limit"] = json!(3);
            }),
        ] {
            assert!(limited.is_empty(), "{limited:?}");
        }
        // A limit on one cycle does not cover a second one.
        refused("links[3].round_limit", "cycle", |d| {
            push(d, back_link(Some(3)));
            push(
                d,
                json!({"key": "self", "from": "check", "on": "run.finished",
                       "action": {"kind": "start_node"}, "to": "check"}),
            );
        });
        refused("links[0].round_limit", "cycle", |d| {
            d["links"][0]["on"] = json!("run.finished");
        });
    }

    fn block(on: &str, condition: Value, action: Value) -> Value {
        json!({"name": "rules", "nodes": [], "links": [
            {"key": "b", "on": on, "condition": condition, "action": action}
        ]})
    }

    fn block_problems(raw: Value) -> Vec<String> {
        let def: Definition = serde_json::from_value(raw).expect("readable definition");
        validate(&def, &world())
            .into_iter()
            .map(|p| format!("{}: {}", p.path, p.message))
            .collect()
    }

    #[test]
    fn a_workflow_of_blocks_needs_no_node_and_no_budget() {
        let when = json!({"field": "title", "op": "eq", "value": "x"});
        for action in [
            json!({"kind": "move", "column_id": 1}),
            json!({"kind": "comment", "text": "{issue} by {actor}"}),
            json!({"kind": "create_card", "title": "t", "column_id": 1, "type_id": 4}),
            json!({"kind": "assign", "assignee_id": 5}),
            json!({"kind": "assign", "assignee_id": null}),
            json!({"kind": "add_label", "label_id": 7}),
            json!({"kind": "remove_label", "label_id": 7}),
        ] {
            let found = block_problems(block("issue.updated", when.clone(), action.clone()));
            assert!(found.is_empty(), "{action} {found:?}");
        }
    }

    #[test]
    fn a_block_that_mentions_an_agent_needs_a_budget() {
        let mut raw = block(
            "issue.created",
            json!({}),
            json!({"kind": "comment", "text": "@Bot look"}),
        );
        let found = block_problems(raw.clone());
        assert!(found.iter().any(|p| p.starts_with("budget: ")), "{found:?}");
        raw["budget"] = json!({"max_runs_per_day": 1});
        assert!(block_problems(raw).is_empty());
    }

    #[test]
    fn what_only_a_block_does_is_refused_on_a_node() {
        refused("links[0].action", "only an action block", |d| {
            d["links"][0]["action"] = json!({"kind": "add_label", "label_id": 7});
        });
        let found = block_problems(block(
            "issue.updated",
            json!({}),
            json!({"kind": "add_label", "label_id": 7}),
        ));
        assert!(
            found.iter().any(|p| p.contains("trigger itself")),
            "{found:?}"
        );
    }

    fn chain(links: Value) -> Vec<String> {
        block_problems(json!({"name": "rules", "links": links}))
    }

    fn says(found: &[String], path: &str, words: &str) {
        assert!(
            found
                .iter()
                .any(|p| p.starts_with(path) && p.contains(words)),
            "{path} {words}: {found:?}"
        );
    }

    #[test]
    fn a_block_that_starts_an_agent_needs_a_budget_and_a_known_agent() {
        let start = |action: Value| {
            block(
                "issue.created",
                json!({}),
                // `kind` last, so that a case can leave the rest out.
                action,
            )
        };
        let found = block_problems(start(json!({"kind": "start_agent", "agent": "bot"})));
        says(&found, "budget", "needs a budget");
        let mut sound = start(
            json!({"kind": "start_agent", "agent": "Bot", "context": "Main",
                                     "message": "{{issue.title}}"}),
        );
        sound["budget"] = json!({"max_runs_per_day": 1});
        assert_eq!(block_problems(sound), Vec::<String>::new());

        for (field, value, words) in [
            ("agent", "nobody", "unknown agent"),
            ("agent", "stranger", "not registered"),
            // One that does not exist yet is made, as a rule makes it.
            ("context", "old", "archived"),
            ("message", "{{nope}}", "nope"),
        ] {
            let mut action = json!({"kind": "start_agent", "agent": "bot"});
            action[field] = json!(value);
            let found = block_problems(start(action));
            says(&found, &format!("links[0].action.{field}"), words);
        }
        let go = json!({"kind": "start_agent", "agent": "bot"});
        let found = block_problems(block(
            "run.finished",
            json!({"field": "run_outcome",
            "op": "eq", "value": "success"}),
            go.clone(),
        ));
        says(&found, "links[0].round_limit", "cycle");
    }

    #[test]
    fn a_block_may_start_the_cards_team_without_naming_a_context() {
        let mut raw = block(
            "issue.moved",
            json!({}),
            json!({"kind": "start_agent", "agent": CARD_TEAM}),
        );
        raw["budget"] = json!({"max_runs_per_day": 1});
        assert_eq!(block_problems(raw.clone()), Vec::<String>::new());
        raw["links"][0]["action"]["context"] = json!("Main");
        says(
            &block_problems(raw),
            "links[0].action.context",
            "its own context",
        );
    }

    #[test]
    fn a_start_agent_block_has_no_node_and_one_per_run_of_blocks() {
        let go = json!({"kind": "start_agent", "agent": "bot"});
        let found = chain(json!([
            {"key": "a", "on": "issue.created", "action": go},
            {"key": "b", "after": "a", "action": {"kind": "comment", "text": "x"}},
            {"key": "c", "after": "b", "action": go},
        ]));
        says(&found, "links[2].action", "one active run");
        // A block that waits starts its agent in a run of its own.
        let found = chain(json!([
            {"key": "a", "on": "issue.created", "action": go},
            {"key": "b", "after": "a", "settle_seconds": 60, "action": go},
        ]));
        assert!(
            !found.iter().any(|p| p.contains("one active run")),
            "{found:?}"
        );
        let found = chain(json!([{"key": "a", "on": "issue.created", "action": go, "to": "n"}]));
        says(&found, "links[0].action", "action block");
    }

    #[test]
    fn blocks_follow_a_block_in_a_straight_line() {
        let head = json!({"key": "a", "on": "issue.created",
                          "action": {"kind": "comment", "text": "hi"}});
        let then = |key: &str, after: &str| json!({"key": key, "after": after, "action": {"kind": "add_label", "label_id": 7}});
        assert!(chain(json!([head, then("b", "a"), then("c", "b")])).is_empty());

        says(
            &chain(json!([head, then("b", "x")])),
            "links[1].after",
            "not an action block",
        );
        says(
            &chain(json!([head, then("b", "c"), then("c", "b")])),
            "links[1].after",
            "circle",
        );
        says(
            &chain(json!([head, then("b", "a"), then("c", "a")])),
            "links[2].after",
            "already follows",
        );
        let mut both = then("b", "a");
        both["on"] = json!("issue.created");
        says(&chain(json!([head, both])), "links[1].on", "no event");
        let mut limited = then("b", "a");
        limited["round_limit"] = json!(2);
        says(
            &chain(json!([head, limited.clone()])),
            "links[1].round_limit",
            "first",
        );
        limited["settle_seconds"] = json!(5);
        assert!(chain(json!([head, limited])).is_empty());
    }

    #[test]
    fn a_chain_that_would_trigger_itself_is_refused() {
        let found = chain(json!([
            {"key": "a", "on": "comment.created", "action": {"kind": "add_label", "label_id": 7}},
            {"key": "b", "after": "a", "action": {"kind": "comment", "text": "again"}},
        ]));
        says(&found, "links[0].condition", "trigger itself");
    }

    #[test]
    fn a_budget_is_required() {
        refused("budget", "needs a budget", |d| d["budget"] = json!({}));
        refused("budget.max_runs_per_day", "must be", |d| {
            d["budget"]["max_runs_per_day"] = json!(0);
        });
    }

    #[test]
    fn keys_and_sizes_are_checked() {
        refused("nodes[1].key", "duplicate", |d| {
            d["nodes"][1]["key"] = json!("build");
        });
        refused("links[1].key", "duplicate", |d| {
            d["links"][1]["key"] = json!("start");
        });
        refused("nodes[0].message", "characters", |d| {
            d["nodes"][0]["message"] = json!("x".repeat(MAX_MESSAGE_CHARS + 1));
        });
        refused("nodes[0].batch.count", "needs a count", |d| {
            d["nodes"][0]["batch"] = json!({"mode": "count"});
        });
        refused("nodes", "node", |d| {
            d["nodes"] = json!([]);
            d["links"] = json!([]);
        });
        refused("nodes[0].rights", "twice", |d| {
            d["nodes"][0]["rights"] = json!(["read", "read"]);
        });
        refused("name", "validate", |d| d["name"] = json!("validate"));
    }
}
