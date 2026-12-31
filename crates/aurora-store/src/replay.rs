//! Rebuilds state from the event log alone and reads the same model from the
//! tables, so the two can be compared ([`replay`], [`table_snapshot`],
//! [`diff`]). It is the event/state agreement behind the invariant checker
//! (`invariants.rs`) and behind the replay test in `tests_events.rs`.
//!
//! # What is modelled
//!
//! Projects (key, name), columns (names), issue types, labels, issues (project,
//! number, title, type, column, assignee, parent, initiative, priority, labels,
//! archived), initiatives (name, status, target date), their requirements
//! (text, kind, status, order) and the links between them, links, comments
//! (issue, parent, author, mentions, edited, deleted; only the ones a reader
//! sees), documents (parent, title, archived, revision, body length), document
//! links (to issues and initiatives), registered agents (name, user, triggers, limits, allowed projects, placement
//! and tool),
//! registered extensions (name, version, enabled, permissions),
//! webhooks (project, name, enabled),
//! dashboards (name, title),
//! the changes of tasks (issue, state, which revisions, in order),
//! the reviews of changes (change, revision, state, reviewers, decisions),
//! the length of each project's rules text, the prompt template overrides
//! of each agent (project, issue type, text length), whether a project has a
//! repository path and a base branch (never their values), and each run's
//! agent, issue, status, the branch of its working copy and the remote worker
//! that claimed it (leases and cancel requests are operational and checked by
//! `runs.remote` instead). A working copy's
//! state is operational (the disk is the authority and a cancel settles it
//! after the run's last event), so it is checked by `runs.worktrees` instead.
//!
//! # What the events do not carry, so it is not compared
//!
//! Issue and initiative descriptions (only ever in the log as "changed"),
//! comment and document body text (the log has the length only), the order of
//! columns and of issues inside a column (`position`), timestamps, the
//! agent's command, arguments, model, instructions, working directory and
//! description (the log never holds them: they may be secrets), users, API
//! keys and sessions (`user.*` and `key.*` events are accepted and ignored),
//! remote workers and their settings (`worker.*`, likewise),
//! and the request log. Document bodies are covered by the revision chain
//! check instead.
//!
//! An event kind this module does not know is an error, so a new kind cannot be
//! added without teaching the replay about it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;

use rusqlite::Connection;
use serde_json::Value;

use crate::StoreError;
use crate::events::Event;
use crate::outcome::RunOutcome;
use crate::runs::RunStatus;

type Res<T> = Result<T, String>;

#[derive(Debug, PartialEq, Default)]
pub struct Snapshot {
    /// project id -> (key, name)
    pub projects: BTreeMap<i64, (String, String)>,
    /// project id -> column names, sorted
    pub columns: BTreeMap<i64, Vec<String>>,
    /// id -> (project id, name)
    pub types: BTreeMap<i64, (i64, String)>,
    /// id -> (project id, name, color)
    pub labels: BTreeMap<i64, (i64, String, String)>,
    /// issue id -> issue
    pub issues: BTreeMap<i64, IssueSnap>,
    /// cycle id -> (project id, name, state, initiative, position)
    pub cycles: BTreeMap<i64, (i64, String, String, Option<i64>, i64)>,
    /// (cycle id, issue id) of every card a cycle holds
    pub cycle_cards: BTreeMap<(i64, i64), ()>,
    /// initiative id -> initiative
    pub initiatives: BTreeMap<i64, InitiativeSnap>,
    /// requirement id -> (initiative id, text, kind, status)
    pub requirements: BTreeMap<i64, (i64, String, String, String)>,
    /// initiative id -> its requirement ids in order; only initiatives that
    /// have some
    pub requirement_order: BTreeMap<i64, Vec<i64>>,
    /// link id -> (kind, from initiative, to initiative)
    pub initiative_links: BTreeMap<i64, (String, i64, i64)>,
    /// link id -> (kind, project id, from number, to number); a `relates` link
    /// has the lower number first
    pub links: BTreeMap<i64, (String, i64, i64, i64)>,
    /// comment id -> comment, for the comments a reader sees
    pub comments: BTreeMap<i64, CommentSnap>,
    /// document id -> document, archived ones included
    pub docs: BTreeMap<i64, DocSnap>,
    /// document link id -> (document id, "issue" or "initiative", issue number or initiative id)
    pub doc_links: BTreeMap<i64, (i64, String, i64)>,
    /// agent id -> agent, without the command, arguments and instructions: the
    /// log never holds them
    pub agents: BTreeMap<i64, AgentSnap>,
    /// project id -> length of the project's rules text; only projects that have rules
    pub rules: BTreeMap<i64, i64>,
    /// (agent id, project key, issue type id) -> length of the prompt template
    /// override; the text itself is never in the log
    pub templates: BTreeMap<(i64, String, Option<i64>), i64>,
    /// run id -> run (agent, project, issue number, status, branch of its
    /// working copy)
    pub runs: BTreeMap<i64, (i64, i64, i64, String, Option<String>)>,
    /// run id -> how it ended; only finished runs
    pub run_outcomes: BTreeMap<i64, String>,
    /// run id -> the remote worker that claimed it; only claimed runs
    pub run_workers: BTreeMap<i64, i64>,
    /// project id -> (has a repository path, has a base branch); only projects
    /// that have either. The values themselves are never in the log.
    pub repos: BTreeMap<i64, (bool, bool)>,
    /// project id -> the pinned coordinator notes document; only projects
    /// that have one
    pub notes: BTreeMap<i64, i64>,
    /// context id -> (agent id, name, status, instructions version); the
    /// saved session and the instructions text are never in the log
    pub contexts: BTreeMap<i64, (i64, String, String, i64)>,
    /// extension id -> (name, version, enabled, permissions); the key is never in the log
    pub extensions: BTreeMap<i64, (String, String, bool, Vec<String>)>,
    /// automation id -> (project id, name, enabled, trigger event); the
    /// conditions and actions are not compared
    pub automations: BTreeMap<i64, (i64, String, bool, String)>,
    /// workflow id -> (project id, name, enabled, version); the nodes and
    /// links are not compared
    pub workflows: BTreeMap<i64, (i64, String, bool, i64)>,
    /// webhook id -> (project id, name, enabled); the URL and the secret are
    /// never compared (the log holds the host only)
    pub webhooks: BTreeMap<i64, (i64, String, bool)>,
    /// dashboard id -> (name, title); the widgets are not compared
    pub dashboards: BTreeMap<i64, (String, String)>,
    /// change id -> (issue id, state, revision ids oldest first)
    pub changes: BTreeMap<i64, (i64, String, Vec<i64>)>,
    /// review id -> (change id, revision id, state, reviewer user ids sorted,
    /// decision ids oldest first)
    pub reviews: BTreeMap<i64, ReviewSnap>,
}

/// (change id, revision id, state, reviewer user ids sorted, decision ids)
pub type ReviewSnap = (i64, i64, String, Vec<i64>, Vec<i64>);

#[derive(Debug, PartialEq)]
pub struct AgentSnap {
    pub name: String,
    pub user_id: i64,
    pub on_assign: bool,
    pub on_mention: bool,
    pub enabled: bool,
    pub max_concurrent: i64,
    pub timeout_seconds: i64,
    pub projects: Vec<String>,
    pub placement: String,
    pub tool: Option<String>,
}

/// What the log can say about a document: where it is, its title, its
/// revision number and the size of its body.
#[derive(Debug, PartialEq)]
pub struct DocSnap {
    pub project_id: i64,
    pub parent: Option<i64>,
    pub title: String,
    pub archived: bool,
    pub revision: i64,
    pub chars: i64,
}

#[derive(Debug, PartialEq)]
pub struct CommentSnap {
    pub issue_id: i64,
    pub parent: Option<i64>,
    pub author: i64,
    pub mentions: Vec<String>,
    pub edited: bool,
    pub deleted: bool,
}

/// The description is only in the log as a change, never at creation, so it
/// is not modelled.
#[derive(Debug, PartialEq)]
pub struct InitiativeSnap {
    pub project_id: i64,
    pub name: String,
    pub status: String,
    pub target_date: Option<String>,
}

#[derive(Debug, PartialEq)]
pub struct IssueSnap {
    pub project_id: i64,
    pub number: i64,
    pub title: String,
    pub type_id: i64,
    pub column_id: i64,
    pub assignee_id: Option<i64>,
    pub parent: Option<i64>,
    pub initiative: Option<i64>,
    pub priority: Option<String>,
    pub labels: Vec<i64>,
    pub archived: bool,
}

fn text(value: &Value) -> Res<String> {
    value
        .as_str()
        .map(String::from)
        .ok_or_else(|| format!("expected text, found {value}"))
}

fn int(value: &Value) -> Res<i64> {
    value
        .as_i64()
        .ok_or_else(|| format!("expected a number, found {value}"))
}

fn flag(value: &Value) -> Res<bool> {
    value
        .as_bool()
        .ok_or_else(|| format!("expected true or false, found {value}"))
}

/// Text the log keeps out of its payloads: `{"changed": true, "chars": n}`.
fn text_length(value: &Value) -> Res<i64> {
    if value["changed"] != Value::Bool(true) {
        return Err(format!(
            "expected {{\"changed\": true, \"chars\": n}}, found {value}"
        ));
    }
    int(&value["chars"])
}

fn list(value: &Value) -> Res<&Vec<Value>> {
    value
        .as_array()
        .ok_or_else(|| format!("expected a list, found {value}"))
}

fn strings(value: &Value) -> Res<Vec<String>> {
    list(value)?.iter().map(text).collect()
}

fn ids(value: &Value) -> Res<Vec<i64>> {
    list(value)?.iter().map(int).collect()
}

fn changes(payload: &Value) -> Res<&serde_json::Map<String, Value>> {
    payload["changes"]
        .as_object()
        .ok_or_else(|| "no changes object".to_string())
}

fn entry<'a, V>(map: &'a mut BTreeMap<i64, V>, id: i64, what: &str) -> Res<&'a mut V> {
    map.get_mut(&id)
        .ok_or_else(|| format!("{what} {id} does not exist at this point of the log"))
}

fn doc_target(target: &Value) -> Res<(String, i64)> {
    match text(&target["kind"])?.as_str() {
        "issue" => Ok(("issue".to_string(), int(&target["number"])?)),
        "initiative" => Ok(("initiative".to_string(), int(&target["id"])?)),
        other => Err(format!("unknown document link target {other}")),
    }
}

pub fn link_snap(kind: &str, pid: i64, from: i64, to: i64) -> (String, i64, i64, i64) {
    if kind == "relates" {
        (kind.to_string(), pid, from.min(to), from.max(to))
    } else {
        (kind.to_string(), pid, from, to)
    }
}

/// What readers see: a deleted reply is gone, a deleted top-level comment only
/// stays while a live reply hangs off it, and a deleted comment has no mentions.
pub fn visible(comments: &mut BTreeMap<i64, CommentSnap>) {
    let with_replies: BTreeSet<i64> = comments
        .values()
        .filter(|c| !c.deleted)
        .filter_map(|c| c.parent)
        .collect();
    let gone: Vec<i64> = comments
        .iter()
        .filter(|(id, c)| c.deleted && (c.parent.is_some() || !with_replies.contains(id)))
        .map(|(id, _)| *id)
        .collect();
    for id in gone {
        comments.remove(&id);
    }
    for c in comments.values_mut().filter(|c| c.deleted) {
        c.mentions.clear();
    }
}

/// The events that have no project: users, keys and the agent registry. `true`
/// when `e` was one of them.
fn apply_registry(s: &mut Snapshot, e: &Event) -> Res<bool> {
    let p = &e.payload;
    // A team's base belongs to a project, unlike the team; neither is modelled.
    if e.kind.starts_with("team.base_") {
        return Ok(true);
    }
    match e.kind.as_str() {
        // Users, their preferences and keys are not modelled here.
        "user.created"
        | "user.password_reset"
        | "user.preference_changed"
        | "key.created"
        | "key.rotated"
        | "key.revoked" => {}
        // Teams are not modelled here.
        "team.created" | "team.updated" | "team.deleted" => {}
        // Workers, their keys and settings are not modelled here, like users.
        "worker.paired" | "worker.revoked" | "worker.settings_changed" => {}
        // Server settings are not modelled here either.
        "setting.changed" => {}
        // Backup outcomes (see `snapshot::record_event`) change no modelled state.
        "backup.failed" | "backup.drill_passed" | "backup.drill_failed" => {}
        "agent.created" => {
            s.agents.insert(
                e.entity_id,
                AgentSnap {
                    name: text(&p["name"])?,
                    user_id: int(&p["user_id"])?,
                    on_assign: flag(&p["on_assign"])?,
                    on_mention: flag(&p["on_mention"])?,
                    enabled: flag(&p["enabled"])?,
                    max_concurrent: int(&p["max_concurrent"])?,
                    timeout_seconds: int(&p["timeout_seconds"])?,
                    projects: strings(&p["projects"])?,
                    // Events from before remote workers carry neither.
                    placement: p["placement"].as_str().unwrap_or("server").to_string(),
                    tool: p["tool"].as_str().map(str::to_string),
                },
            );
        }
        "agent.updated" => {
            let agent = entry(&mut s.agents, e.entity_id, "agent")?;
            for (field, change) in changes(p)? {
                let to = &change["to"];
                match field.as_str() {
                    "on_assign" => agent.on_assign = flag(to)?,
                    "on_mention" => agent.on_mention = flag(to)?,
                    "enabled" => agent.enabled = flag(to)?,
                    "max_concurrent" => agent.max_concurrent = int(to)?,
                    "timeout_seconds" => agent.timeout_seconds = int(to)?,
                    // Budget limits are not modelled here.
                    "max_cost_micros" | "max_run_seconds" => {}
                    // Nor are context settings and rights.
                    "context_mode" | "manage_contexts" | "manage_automations"
                    | "manage_workflows" | "role" | "auto_restart" | "creates_tasks" => {}
                    "projects" => agent.projects = strings(to)?,
                    "placement" => agent.placement = text(to)?,
                    "tool" => agent.tool = to.as_str().map(str::to_string),
                    // Text that may hold a secret: the log only says it changed.
                    "description" | "command" | "args" | "model" | "instructions" | "work_dir" => {
                        if change != &serde_json::json!({ "changed": true }) {
                            return Err(format!("{field} change carries text: {change}"));
                        }
                    }
                    other => return Err(format!("unknown agent field {other}")),
                }
            }
        }
        "agent.context_rules_changed" => {
            entry(&mut s.agents, e.entity_id, "agent")?;
        }
        "agent.deleted" => {
            s.agents.remove(&e.entity_id);
            // The database deletes the agent's template overrides with it.
            s.templates.retain(|(agent, _, _), _| *agent != e.entity_id);
        }
        "prompt_template.saved" => {
            entry(&mut s.agents, e.entity_id, "agent")?;
            if int(&p["agent_id"])? != e.entity_id {
                return Err("the event names another agent than its entity".into());
            }
            let scope = (e.entity_id, text(&p["project"])?, p["issue_type"].as_i64());
            let existed = s
                .templates
                .insert(scope, text_length(&p["body"])?)
                .is_some();
            if existed == flag(&p["created"])? {
                return Err("the event's `created` does not match the log before it".into());
            }
        }
        "prompt_template.deleted" => {
            let scope = (
                int(&p["agent_id"])?,
                text(&p["project"])?,
                p["issue_type"].as_i64(),
            );
            if s.templates.remove(&scope).is_none() || scope.0 != e.entity_id {
                return Err("no such template override at this point of the log".into());
            }
        }
        "agent_context.created" => {
            entry(&mut s.agents, int(&p["agent_id"])?, "agent")?;
            s.contexts.insert(
                e.entity_id,
                (
                    int(&p["agent_id"])?,
                    text(&p["name"])?,
                    "active".into(),
                    int(&p["instructions_version"])?,
                ),
            );
        }
        "agent_context.renamed" => {
            entry(&mut s.contexts, e.entity_id, "context")?.1 = text(&p["to"])?;
        }
        "agent_context.instructions_changed" => {
            entry(&mut s.contexts, e.entity_id, "context")?.3 = int(&p["version"])?;
        }
        "agent_context.reset" | "agent_context.restarted" => {
            entry(&mut s.contexts, e.entity_id, "context")?;
        }
        "agent_context.instructions_approved" => {
            let context = entry(&mut s.contexts, e.entity_id, "context")?;
            if context.3 != int(&p["version"])? {
                return Err("the approval names another version than the log before it".into());
            }
        }
        "agent_context.deleted" => {
            if s.contexts.remove(&e.entity_id).is_none() {
                return Err("no such context at this point of the log".into());
            }
        }
        "agent_context.archived" => {
            entry(&mut s.contexts, e.entity_id, "context")?.2 = "archived".into();
        }
        "extension.registered" => {
            s.extensions.insert(
                e.entity_id,
                (
                    text(&p["name"])?,
                    text(&p["version"])?,
                    flag(&p["enabled"])?,
                    strings(&p["permissions"])?,
                ),
            );
        }
        "extension.updated" => {
            let ext = entry(&mut s.extensions, e.entity_id, "extension")?;
            ext.1 = text(&p["version"])?;
            ext.3 = strings(&p["permissions"])?;
        }
        "extension.disabled" => {
            entry(&mut s.extensions, e.entity_id, "extension")?.2 = false;
        }
        "extension.enabled" => {
            entry(&mut s.extensions, e.entity_id, "extension")?.2 = true;
        }
        "extension.deleted" => {
            if s.extensions.remove(&e.entity_id).is_none() {
                return Err("no such extension at this point of the log".into());
            }
        }
        "dashboard.created" => {
            s.dashboards
                .insert(e.entity_id, (text(&p["name"])?, text(&p["title"])?));
        }
        "dashboard.updated" => {
            entry(&mut s.dashboards, e.entity_id, "dashboard")?.1 = text(&p["title"])?;
        }
        "dashboard.deleted" => {
            if s.dashboards.remove(&e.entity_id).is_none() {
                return Err("no such dashboard at this point of the log".into());
            }
        }
        _ => return Ok(false),
    }
    if e.project_id.is_some() {
        return Err(format!("{} must have no project", e.kind));
    }
    Ok(true)
}

/// Rebuilds the model event by event, so a long log need not be held in memory.
#[derive(Default)]
pub struct Replayer {
    snapshot: Snapshot,
}

impl Replayer {
    /// Applies the next event, oldest first. The error names the event that
    /// does not fit what came before it.
    pub fn push(&mut self, e: &Event) -> Result<(), String> {
        apply(&mut self.snapshot, e).map_err(|why| format!("event {} ({}): {why}", e.id, e.kind))
    }

    pub fn finish(self) -> Snapshot {
        let mut s = self.snapshot;
        visible(&mut s.comments);
        for names in s.columns.values_mut() {
            names.sort();
        }
        s
    }
}

/// Rebuilds the model from `log` (oldest first).
pub fn replay(log: &[Event]) -> Result<Snapshot, String> {
    let mut replayer = Replayer::default();
    for e in log {
        replayer.push(e)?;
    }
    Ok(replayer.finish())
}

fn apply(s: &mut Snapshot, e: &Event) -> Res<()> {
    if apply_registry(s, e)? {
        return Ok(());
    }
    let pid = e.project_id.ok_or("the event has no project")?;
    let p = &e.payload;
    match e.kind.as_str() {
        "project.created" => {
            s.projects
                .insert(pid, (text(&p["key"])?, text(&p["name"])?));
            s.columns.insert(pid, strings(&p["columns"])?);
        }
        "project.updated" => {
            let project = entry(&mut s.projects, pid, "project")?;
            if let Some(name) = p.get("name") {
                project.1 = text(name)?;
            }
            if let Some(rules) = p.get("rules") {
                match text_length(rules)? {
                    0 => s.rules.remove(&pid),
                    chars => s.rules.insert(pid, chars),
                };
            }
            for (field, slot) in [("repo_path", 0), ("base_branch", 1)] {
                if let Some(change) = p.get(field) {
                    let set = change["set"]
                        .as_bool()
                        .ok_or_else(|| format!("{field} has no boolean set"))?;
                    let flags = s.repos.entry(pid).or_default();
                    if slot == 0 {
                        flags.0 = set;
                    } else {
                        flags.1 = set;
                    }
                    if *flags == (false, false) {
                        s.repos.remove(&pid);
                    }
                }
            }
        }
        // Counts only; the imported objects have their own events.
        "import.finished" => {}
        "project.notes_pinned" => {
            s.notes.insert(pid, int(&p["document_id"])?);
        }
        "project.notes_unpinned" => {
            if s.notes.remove(&pid) != Some(int(&p["document_id"])?) {
                return Err("the unpinned notes were not the pinned ones".into());
            }
        }
        "column.created" => entry(&mut s.columns, pid, "project columns")?.push(text(&p["name"])?),
        "column.renamed" => {
            let names = entry(&mut s.columns, pid, "project columns")?;
            let old = text(&p["previous_name"])?;
            let at = names
                .iter()
                .position(|n| *n == old)
                .ok_or_else(|| format!("no column {old}"))?;
            names[at] = text(&p["name"])?;
        }
        "column.deleted" => {
            let names = entry(&mut s.columns, pid, "project columns")?;
            let old = text(&p["name"])?;
            let at = names
                .iter()
                .position(|n| *n == old)
                .ok_or_else(|| format!("no column {old}"))?;
            names.remove(at);
        }
        "column.reordered" => {}
        "issue_type.created" => {
            s.types.insert(e.entity_id, (pid, text(&p["name"])?));
        }
        "issue_type.renamed" => {
            entry(&mut s.types, e.entity_id, "issue type")?.1 = text(&p["name"])?
        }
        "issue_type.deleted" => {
            s.types.remove(&e.entity_id);
        }
        "label.created" => {
            s.labels
                .insert(e.entity_id, (pid, text(&p["name"])?, text(&p["color"])?));
        }
        "label.renamed" => entry(&mut s.labels, e.entity_id, "label")?.1 = text(&p["name"])?,
        "label.recolored" => entry(&mut s.labels, e.entity_id, "label")?.2 = text(&p["color"])?,
        "label.deleted" => {
            s.labels.remove(&e.entity_id);
            for issue in s.issues.values_mut().filter(|i| i.project_id == pid) {
                issue.labels.retain(|l| *l != e.entity_id);
            }
        }
        "issue.created" => {
            s.issues.insert(
                e.entity_id,
                IssueSnap {
                    project_id: pid,
                    number: int(&p["number"])?,
                    title: text(&p["title"])?,
                    type_id: int(&p["type_id"])?,
                    column_id: int(&p["column_id"])?,
                    assignee_id: p["assignee_id"].as_i64(),
                    parent: p["parent"].as_i64(),
                    initiative: p["initiative"].as_i64(),
                    priority: p["priority"].as_str().map(String::from),
                    labels: ids(&p["labels"])?,
                    archived: false,
                },
            );
        }
        "cycle.created" => {
            s.cycles.insert(
                e.entity_id,
                (
                    pid,
                    text(&p["name"])?,
                    text(&p["state"])?,
                    p["initiative_id"].as_i64(),
                    int(&p["position"])?,
                ),
            );
        }
        "cycle.updated" => {
            let cycle = entry(&mut s.cycles, e.entity_id, "cycle")?;
            for (field, change) in p["changes"].as_object().ok_or("no changes")? {
                let to = &change["to"];
                match field.as_str() {
                    "name" => cycle.1 = text(to)?,
                    "initiative_id" => cycle.3 = to.as_i64(),
                    "position" => cycle.4 = int(to)?,
                    // The texts are in the log for the audit trail only.
                    "objective" | "criteria" => {}
                    other => return Err(format!("unknown cycle field {other}")),
                }
            }
        }
        "cycle.state_changed" => {
            entry(&mut s.cycles, e.entity_id, "cycle")?.2 = text(&p["to"])?;
        }
        "initiative.created" => {
            s.initiatives.insert(
                e.entity_id,
                InitiativeSnap {
                    project_id: pid,
                    name: text(&p["name"])?,
                    status: text(&p["status"])?,
                    target_date: p["target_date"].as_str().map(String::from),
                },
            );
        }
        "initiative.updated" => {
            let initiative = entry(&mut s.initiatives, e.entity_id, "initiative")?;
            for (field, change) in changes(p)? {
                let to = &change["to"];
                match field.as_str() {
                    "name" => initiative.name = text(to)?,
                    "status" => initiative.status = text(to)?,
                    "target_date" => initiative.target_date = to.as_str().map(String::from),
                    "description" => {}
                    other => return Err(format!("unknown initiative field {other}")),
                }
            }
        }
        "initiative.deleted" => {
            // The deleted initiative's issues are unassigned by their own
            // issue.updated events, which come first.
            if s.issues.values().any(|i| i.initiative == Some(e.entity_id)) {
                return Err("issues still point at the deleted initiative".into());
            }
            s.initiatives.remove(&e.entity_id);
            // The database deletes its requirements and links with it.
            s.requirements.retain(|_, r| r.0 != e.entity_id);
            s.requirement_order.remove(&e.entity_id);
            s.initiative_links
                .retain(|_, (_, from, to)| *from != e.entity_id && *to != e.entity_id);
        }
        "initiative.requirement_added" => {
            entry(&mut s.initiatives, e.entity_id, "initiative")?;
            let id = int(&p["requirement_id"])?;
            s.requirements.insert(
                id,
                (
                    e.entity_id,
                    text(&p["text"])?,
                    text(&p["kind"])?,
                    text(&p["status"])?,
                ),
            );
            s.requirement_order.entry(e.entity_id).or_default().push(id);
        }
        "initiative.requirement_updated" => {
            let id = int(&p["requirement_id"])?;
            let requirement = entry(&mut s.requirements, id, "requirement")?;
            for (field, change) in changes(p)? {
                let to = text(&change["to"])?;
                match field.as_str() {
                    "text" => requirement.1 = to,
                    "kind" => requirement.2 = to,
                    "status" => requirement.3 = to,
                    other => return Err(format!("unknown requirement field {other}")),
                }
            }
        }
        "initiative.requirement_moved" => {
            let order = entry(&mut s.requirement_order, e.entity_id, "requirements of")?;
            let (id, other) = (int(&p["requirement_id"])?, int(&p["swapped_with"])?);
            let at = |wanted: i64| order.iter().position(|r| *r == wanted);
            match (at(id), at(other)) {
                (Some(a), Some(b)) if a.abs_diff(b) == 1 => order.swap(a, b),
                _ => return Err("the moved requirements are not next to each other".into()),
            }
        }
        "initiative.requirement_removed" => {
            let id = int(&p["requirement_id"])?;
            if s.requirements.remove(&id).is_none() {
                return Err("no such requirement at this point of the log".into());
            }
            let order = entry(&mut s.requirement_order, e.entity_id, "requirements of")?;
            order.retain(|r| *r != id);
            if order.is_empty() {
                s.requirement_order.remove(&e.entity_id);
            }
        }
        "initiative.link_added" => {
            s.initiative_links.insert(
                int(&p["id"])?,
                (text(&p["kind"])?, int(&p["from"])?, int(&p["to"])?),
            );
        }
        "initiative.link_removed" => {
            if s.initiative_links.remove(&int(&p["id"])?).is_none() {
                return Err("no such initiative link at this point of the log".into());
            }
        }
        "issue.updated" => {
            if let Some(change) = changes(p)?.get("cycle") {
                if let Some(from) = change["from"].as_i64() {
                    s.cycle_cards.remove(&(from, e.entity_id));
                }
                if let Some(to) = change["to"].as_i64() {
                    s.cycle_cards.insert((to, e.entity_id), ());
                }
            }
            let issue = entry(&mut s.issues, e.entity_id, "issue")?;
            for (field, change) in changes(p)? {
                let to = &change["to"];
                match field.as_str() {
                    "title" => issue.title = text(to)?,
                    "type_id" => issue.type_id = int(to)?,
                    "assignee_id" => issue.assignee_id = to.as_i64(),
                    "parent" => issue.parent = to.as_i64(),
                    "initiative" => issue.initiative = to.as_i64(),
                    "priority" => issue.priority = to.as_str().map(String::from),
                    "labels" => issue.labels = ids(to)?,
                    // The description is only in the log as a change, never at creation.
                    "description" => {}
                    // Project contexts are not modelled here.
                    "context_id" => {}
                    // Applied above, to the cycle's cards.
                    "cycle" => {}
                    other => return Err(format!("unknown issue field {other}")),
                }
            }
        }
        "issue.moved" => {
            entry(&mut s.issues, e.entity_id, "issue")?.column_id = int(&p["to"]["column_id"])?;
        }
        "issue.archived" => entry(&mut s.issues, e.entity_id, "issue")?.archived = true,
        "issue.unarchived" => entry(&mut s.issues, e.entity_id, "issue")?.archived = false,
        "link.added" => {
            let snap = link_snap(
                &text(&p["kind"])?,
                pid,
                int(&p["from"]["number"])?,
                int(&p["to"]["number"])?,
            );
            s.links.insert(int(&p["link_id"])?, snap);
        }
        "link.removed" => {
            s.links.remove(&int(&p["link_id"])?);
        }
        "comment.created" => {
            s.comments.insert(
                int(&p["comment_id"])?,
                CommentSnap {
                    issue_id: e.entity_id,
                    parent: p["parent"].as_i64(),
                    author: int(&p["author"]["id"])?,
                    mentions: strings(&p["mentions"])?,
                    edited: false,
                    deleted: false,
                },
            );
        }
        "comment.edited" => {
            let c = entry(&mut s.comments, int(&p["comment_id"])?, "comment")?;
            c.mentions = strings(&p["mentions"])?;
            c.edited = true;
        }
        "issue.comments_moved" => {
            let to = int(&p["to_issue_id"])?;
            for id in p["comment_ids"].as_array().into_iter().flatten() {
                entry(&mut s.comments, int(id)?, "comment")?.issue_id = to;
            }
        }
        "comment.deleted" => {
            entry(&mut s.comments, int(&p["comment_id"])?, "comment")?.deleted = true;
        }
        "mention.created" => {
            // No state of its own: it names a user the comment mentions.
            let c = entry(&mut s.comments, int(&p["comment_id"])?, "comment")?;
            if !c.mentions.contains(&text(&p["user_name"])?) || c.issue_id != e.entity_id {
                return Err("the mention does not match its comment".into());
            }
        }
        "document.created" => {
            s.docs.insert(
                e.entity_id,
                DocSnap {
                    project_id: pid,
                    parent: p["parent"].as_i64(),
                    title: text(&p["title"])?,
                    archived: false,
                    revision: int(&p["revision"])?,
                    chars: int(&p["chars"])?,
                },
            );
        }
        "document.updated" => {
            let doc = entry(&mut s.docs, e.entity_id, "document")?;
            doc.revision = int(&p["revision"])?;
            doc.chars = int(&p["chars"])?;
            for (field, change) in changes(p)? {
                match field.as_str() {
                    "title" => doc.title = text(&change["to"])?,
                    other => return Err(format!("unknown document field {other}")),
                }
            }
        }
        "document.moved" => {
            entry(&mut s.docs, e.entity_id, "document")?.parent = p["to_parent"].as_i64();
        }
        "document.archived" => entry(&mut s.docs, e.entity_id, "document")?.archived = true,
        "document.unarchived" => entry(&mut s.docs, e.entity_id, "document")?.archived = false,
        "document.restored" => {
            let doc = entry(&mut s.docs, e.entity_id, "document")?;
            doc.title = text(&p["title"])?;
            doc.revision = int(&p["revision"])?;
            doc.chars = int(&p["chars"])?;
        }
        "document.link_added" => {
            let (kind, target) = doc_target(&p["target"])?;
            s.doc_links
                .insert(int(&p["link_id"])?, (e.entity_id, kind, target));
        }
        "document.link_removed" => {
            s.doc_links.remove(&int(&p["link_id"])?);
        }
        "run.created" => {
            s.runs.insert(
                e.entity_id,
                (
                    int(&p["agent_id"])?,
                    pid,
                    int(&p["issue"]["number"])?,
                    if p["queued"].as_bool() == Some(true) {
                        "queued"
                    } else {
                        "starting"
                    }
                    .to_string(),
                    p["branch"].as_str().map(str::to_string),
                ),
            );
        }
        "run.promoted" => {
            let run = entry(&mut s.runs, e.entity_id, "run")?;
            if run.3 != "queued" {
                return Err(format!("run {} was promoted from {}", e.entity_id, run.3));
            }
            run.3 = "starting".into();
            run.4 = p["branch"].as_str().map(str::to_string);
            // A claim by a remote worker names it.
            if let Some(worker) = p["worker_id"].as_i64() {
                s.run_workers.insert(e.entity_id, worker);
            }
        }
        // A remote run claimed but never started goes back to the queue.
        "run.requeued" => {
            let run = entry(&mut s.runs, e.entity_id, "run")?;
            if run.3 != "starting" {
                return Err(format!("run {} was requeued from {}", e.entity_id, run.3));
            }
            run.3 = "queued".into();
            run.4 = None;
            if s.run_workers.remove(&e.entity_id).is_none() {
                return Err(format!(
                    "run {} was requeued but no worker held it",
                    e.entity_id
                ));
            }
        }
        // Asking a worker to stop changes nothing until the run ends. The
        // server's own stop names the limit.
        "run.cancel_requested" => {
            if let Some(limit) = p.get("limit") {
                let limit = text(limit)?;
                if !matches!(limit.as_str(), "cost" | "transcript") {
                    return Err(format!(
                        "run {} was asked to stop for an unknown limit {limit}",
                        e.entity_id
                    ));
                }
                int(&p["max"])?;
                int(&p["observed"])?;
            }
            entry(&mut s.runs, e.entity_id, "run")?;
            if !s.run_workers.contains_key(&e.entity_id) {
                return Err(format!(
                    "run {} was asked to stop but no worker holds it",
                    e.entity_id
                ));
            }
        }
        // A refused call changes nothing about the run.
        "run.access_refused" => {
            text(&p["reason"])?;
            entry(&mut s.runs, e.entity_id, "run")?;
        }
        "run.started" => {
            int(&p["pid"])?;
            entry(&mut s.runs, e.entity_id, "run")?.3 = "running".into();
        }
        "run.finished" => {
            let status = text(&p["status"])?;
            // An event written before runs had an outcome is classified the way
            // the migration classified its row.
            let outcome = match p["outcome"].as_str() {
                Some(outcome) => Some(outcome.to_string()),
                None => RunStatus::parse(&status).and_then(|status| {
                    RunOutcome::classify(
                        status,
                        !p["limit_hit"].is_null(),
                        !p["budget_stop"].is_null(),
                        false,
                    )
                    .map(|o| o.as_str().to_string())
                }),
            };
            if let Some(outcome) = outcome {
                s.run_outcomes.entry(e.entity_id).or_insert(outcome);
            }
            entry(&mut s.runs, e.entity_id, "run")?.3 = status;
        }
        "change.created" => {
            text(&p["provider"])?;
            text(&p["identifier"])?;
            s.changes.insert(
                e.entity_id,
                (int(&p["issue_id"])?, text(&p["state"])?, Vec::new()),
            );
        }
        "change.revision_added" => {
            let run = int(&p["run_id"])?;
            entry(&mut s.runs, run, "run")?;
            let revision = int(&p["revision_id"])?;
            entry(&mut s.changes, e.entity_id, "change")?
                .2
                .push(revision);
        }
        "change.state_changed" => {
            let change = entry(&mut s.changes, e.entity_id, "change")?;
            if change.1 != text(&p["from"])? {
                return Err(format!("change {} left a state it was not in", e.entity_id));
            }
            change.1 = text(&p["to"])?;
        }
        "review.opened" => {
            let change = int(&p["change_id"])?;
            let revision = int(&p["revision_id"])?;
            if !entry(&mut s.changes, change, "change")?.2.contains(&revision) {
                return Err(format!(
                    "review {} is of revision {revision}, not of change {change}",
                    e.entity_id
                ));
            }
            let mut reviewers = p["reviewers"]
                .as_array()
                .ok_or_else(|| "no reviewers list".to_string())?
                .iter()
                .map(int)
                .collect::<Res<Vec<i64>>>()?;
            reviewers.sort_unstable();
            s.reviews.insert(
                e.entity_id,
                (change, revision, "open".into(), reviewers, Vec::new()),
            );
        }
        "review.reviewer_requested" => {
            text(&p["kind"])?;
            let user = int(&p["user_id"])?;
            let review = entry(&mut s.reviews, e.entity_id, "review")?;
            if review.3.contains(&user) {
                return Err(format!("reviewer {user} was asked twice"));
            }
            review.3.push(user);
            review.3.sort_unstable();
        }
        "review.decision_recorded" => {
            text(&p["actor_kind"])?;
            text(&p["decision"])?;
            let review = entry(&mut s.reviews, e.entity_id, "review")?;
            if review.2 != text(&p["from"])? {
                return Err(format!("review {} left a state it was not in", e.entity_id));
            }
            review.2 = text(&p["to"])?;
            review.4.push(int(&p["decision_id"])?);
        }
        "automation.created" => {
            s.automations.insert(
                e.entity_id,
                (
                    pid,
                    text(&p["name"])?,
                    flag(&p["enabled"])?,
                    text(&p["trigger"])?,
                ),
            );
        }
        "automation.updated" => {
            let rule = entry(&mut s.automations, e.entity_id, "automation")?;
            rule.1 = text(&p["name"])?;
            rule.3 = text(&p["trigger"])?;
        }
        "automation.enabled" => {
            entry(&mut s.automations, e.entity_id, "automation")?.2 = true;
        }
        "automation.disabled" => {
            entry(&mut s.automations, e.entity_id, "automation")?.2 = false;
        }
        "automation.deleted" => {
            if s.automations.remove(&e.entity_id).is_none() {
                return Err("no such automation at this point of the log".into());
            }
        }
        // Firings are history, not state; a rule may have been deleted since.
        "automation.fired" | "automation.refused" | "automation.rate_limited" => {}
        // Artifacts are files and rows with no state the log is compared with.
        "artifact.created"
        | "artifact.revision_added"
        | "artifact.revision_decided"
        | "artifact.file_removed"
        | "artifact.retention_changed" => {}
        // Stored commands, not state the log is compared with: the events leave
        // the command and the environment out on purpose.
        "test_definition.created" | "test_definition.updated" | "test_definition.deleted" => {}
        // Rules over those definitions; no replayed record changes.
        "validation_policy.changed" => {}
        // Results of those commands; they change nothing the log is compared with.
        "validation_run.queued"
        | "validation_run.started"
        | "validation_run.finished"
        | "validation_run.skipped" => {}
        // A note on the run that an artifact was attached; the run is unchanged.
        "run.artifact_attached" => {
            entry(&mut s.runs, e.entity_id, "run")?;
        }
        // A working copy's state is not compared (see the module docs).
        "run.worktree_removed" => {
            entry(&mut s.runs, e.entity_id, "run")?;
        }
        // The engine's log of what a link did; the definition does not change.
        "workflow.fired"
        | "workflow.batched"
        | "workflow.item_done"
        | "workflow.item_failed"
        | "workflow.refused"
        | "workflow.rate_limited"
        | "workflow.skipped"
        | "workflow.waiting"
        | "workflow.confirmed"
        | "workflow.rejected"
        | "workflow.dismissed"
        | "workflow.paused"
        | "workflow.resumed"
        | "workflow.plan_accepted"
        | "workflow.arranged"
        | "workflow.plan_check"
        | "workflow.plan_validated"
        | "workflow.replan_needed"
        | "workflow.webhook_sent" => {}
        "workflow.created" => {
            s.workflows.insert(
                e.entity_id,
                (
                    pid,
                    text(&p["name"])?,
                    flag(&p["enabled"])?,
                    int(&p["version"])?,
                ),
            );
        }
        "workflow.updated" | "workflow.enabled" | "workflow.disabled" => {
            let workflow = entry(&mut s.workflows, e.entity_id, "workflow")?;
            workflow.1 = text(&p["name"])?;
            workflow.2 = flag(&p["enabled"])?;
            workflow.3 = int(&p["version"])?;
        }
        "workflow.deleted" => {
            if s.workflows.remove(&e.entity_id).is_none() {
                return Err("no such workflow at this point of the log".into());
            }
        }
        "webhook.created" => {
            s.webhooks
                .insert(e.entity_id, (pid, text(&p["name"])?, flag(&p["enabled"])?));
        }
        "webhook.updated" => {
            entry(&mut s.webhooks, e.entity_id, "webhook")?.1 = text(&p["name"])?;
        }
        "webhook.enabled" => {
            entry(&mut s.webhooks, e.entity_id, "webhook")?.2 = true;
        }
        "webhook.disabled" | "webhook.auto_disabled" => {
            entry(&mut s.webhooks, e.entity_id, "webhook")?.2 = false;
        }
        "webhook.deleted" => {
            if s.webhooks.remove(&e.entity_id).is_none() {
                return Err("no such webhook at this point of the log".into());
            }
        }
        // Neither changes a modelled field; a ping is a test, not state.
        "webhook.secret_rotated" | "webhook.ping" => {}
        // The policy and a refused move change no modelled state (the refusal's
        // comment is its own `comment.created` event).
        "completion_policy.updated"
        | "issue.check_failed"
        | "issue.completion_refused"
        | "issue.move_refused"
        | "issue.confirmation_required"
        | "issue.ready_for_confirmation"
        | "issue.confirmed"
        | "issue.sent_back"
        | "intake.updated"
        | "issue.readiness_passed"
        | "issue.readiness_skipped"
        | "issue.readiness_refused"
        | "issue.readiness_marked"
        | "issue.triaged"
        | "issue.triage_stuck"
        | "issue.removal_requested"
        | "issue.removal_explained"
        | "issue.removal_options"
        | "issue.removal_unassessed"
        | "issue.removal_decided"
        | "issue.removal_restored"
        | "issue.removal_waiting"
        | "issue.removal_wait_ended"
        | "issue.removal_reminder"
        | "issue.removal_withdrawn"
        | "run.limit_hit"
        | "issue.areas_changed"
        | "project.areas_changed"
        // Project contexts are not modelled here.
        | "project_context.created"
        | "project_context.updated"
        | "project_context.agent_linked"
        | "project_context.agent_unlinked"
        | "project_context.owner_changed"
        | "project_context.instructions_proposed"
        | "project_context.instructions_approved"
        | "run.hold_overridden"
        | "gate.decided"
        | "gate.overridden"
        // The coordinator's switch and what it took: its changes to the cards
        // are events of their own.
        | "coordinator.updated"
        | "coordinator.queued"
        | "coordinator.retried"
        | "coordinator.asked"
        | "coordinator.call_queued"
        | "coordinator.call_finished"
        | "coordinator.proposal_decided"
        // The state an integration moves is in `change.state_changed`.
        | "change.integrated"
        | "change.conflicted"
        // Whether a review's thread is resolved is not modelled here.
        | "review.thread_resolved"
        | "review.thread_reopened"
        // Follows from the cards and status, which are replayed.
        | "initiative.completed"
        // The status an approval sets is in `initiative.updated`.
        | "initiative.approved" => {}
        // Ideas are not modelled here.
        "idea.created"
        | "idea.updated"
        | "idea.requirement_added"
        | "idea.requirement_updated"
        | "idea.requirement_removed"
        | "idea.requirement_moved"
        | "idea.link_added"
        | "idea.link_removed"
        | "idea.document_added"
        | "idea.document_removed"
        | "idea.stage_moved"
        | "idea.approved"
        | "idea.dropped"
        | "idea.done"
        | "idea.questions_asked"
        | "idea.answered"
        | "idea.breakdown_proposed"
        | "idea.breakdown_returned"
        | "idea.breakdown_refused"
        | "idea.breakdown_accepted"
        | "idea.round_limit_reached"
        | "idea.replanning_opened"
        | "idea.planning_card_made"
        | "idea.planning_requested"
        | "idea.planner_needs_attention"
        | "idea.discovery_recorded"
        | "idea.evaluation_written"
        | "idea.evaluation_confirmed"
        | "idea.open_tasks_decided"
        | "idea.auto_accept_changed"
        | "idea.approver_added"
        | "idea.approver_removed" => {}
        // The inbox's assignment and deferral are not modelled here.
        "inbox.assigned" | "inbox.deferred" => {}
        // Chats and a team's chat rules are not modelled here.
        "chat.started" | "chat.said" | "chat.approval_asked" | "agent.chat_rules_changed" => {}
        // Only takes a run's item out of the inbox.
        "run.dismissed" => {}
        other => return Err(format!("the replay does not know the event kind {other}")),
    }
    Ok(())
}

/// Makes every test of this crate that writes an event fail when the replay
/// does not know its kind: `aurora check` would then fail on healthy data.
#[cfg(test)]
pub(crate) fn assert_known(
    project_id: Option<i64>,
    entity: (&str, i64),
    kind: &str,
    payload: &Value,
) {
    let event = Event {
        id: 0,
        project_id,
        project: None,
        kind: kind.to_string(),
        entity_kind: entity.0.to_string(),
        entity_id: entity.1,
        actor: None,
        payload: payload.clone(),
        created: 0,
    };
    // Other errors only say that the empty model lacks what the event changes.
    if let Err(why) = apply(&mut Snapshot::default(), &event) {
        let unknown = ["does not know", "unknown", "has no project"];
        assert!(
            !unknown.iter().any(|part| why.contains(part)),
            "{kind}: {why}; add it to the replay"
        );
    }
}

// ---- the same model, read from the tables ----

/// The model as the tables hold it, for comparison with [`replay`]. Reads with
/// plain SQL so that no page limit or visibility rule of the API gets in the way.
pub fn table_snapshot(conn: &Connection) -> Result<Snapshot, StoreError> {
    let mut s = Snapshot::default();

    let mut stmt = conn.prepare("SELECT id, key, name FROM project")?;
    for row in stmt.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))? {
        let (id, value) = row?;
        s.projects.insert(id, value);
        s.columns.entry(id).or_default();
    }
    let mut stmt = conn.prepare(r#"SELECT project_id, name FROM "column""#)?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
        let (project, name) = row?;
        s.columns.entry(project).or_default().push(name);
    }
    for names in s.columns.values_mut() {
        names.sort();
    }

    let mut stmt = conn.prepare("SELECT id, project_id, name FROM issue_type")?;
    for row in stmt.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))? {
        let (id, value) = row?;
        s.types.insert(id, value);
    }
    let mut stmt = conn.prepare("SELECT id, project_id, name, color FROM label")?;
    for row in stmt.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))? {
        let (id, value) = row?;
        s.labels.insert(id, value);
    }

    let mut stmt = conn.prepare(
        "SELECT i.id, i.project_id, i.number, i.title, i.type_id, i.column_id, i.assignee_id,
                (SELECT p.number FROM issue p WHERE p.id = i.parent_id),
                i.initiative_id, i.priority, i.archived
         FROM issue i",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            IssueSnap {
                project_id: r.get(1)?,
                number: r.get(2)?,
                title: r.get(3)?,
                type_id: r.get(4)?,
                column_id: r.get(5)?,
                assignee_id: r.get(6)?,
                parent: r.get(7)?,
                initiative: r.get(8)?,
                priority: r.get(9)?,
                labels: Vec::new(),
                archived: r.get::<_, i64>(10)? != 0,
            },
        ))
    })?;
    for row in rows {
        let (id, issue) = row?;
        s.issues.insert(id, issue);
    }
    let mut stmt =
        conn.prepare("SELECT issue_id, label_id FROM issue_label ORDER BY issue_id, label_id")?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
        let (issue, label) = row?;
        if let Some(issue) = s.issues.get_mut(&issue) {
            issue.labels.push(label);
        }
    }

    let mut stmt =
        conn.prepare("SELECT id, project_id, name, state, initiative_id, position FROM cycle")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?),
        ))
    })?;
    for row in rows {
        let (id, cycle) = row?;
        s.cycles.insert(id, cycle);
    }

    let mut stmt = conn.prepare("SELECT cycle_id, issue_id FROM cycle_card")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
    for row in rows {
        s.cycle_cards.insert(row?, ());
    }

    let mut stmt =
        conn.prepare("SELECT id, project_id, name, stage, target_date FROM initiative")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            InitiativeSnap {
                project_id: r.get(1)?,
                name: r.get(2)?,
                status: r.get(3)?,
                target_date: r.get(4)?,
            },
        ))
    })?;
    for row in rows {
        let (id, initiative) = row?;
        s.initiatives.insert(id, initiative);
    }

    let mut stmt = conn.prepare(
        "SELECT id, initiative_id, text, kind, status FROM initiative_requirement
         ORDER BY initiative_id, position, id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            (
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ),
        ))
    })?;
    for row in rows {
        let (id, requirement) = row?;
        s.requirement_order
            .entry(requirement.0)
            .or_default()
            .push(id);
        s.requirements.insert(id, requirement);
    }

    let mut stmt =
        conn.prepare("SELECT id, kind, from_initiative, to_initiative FROM initiative_link")?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, i64>(0)?, (r.get(1)?, r.get(2)?, r.get(3)?)))
    })?;
    for row in rows {
        let (id, link) = row?;
        s.initiative_links.insert(id, link);
    }

    let mut stmt = conn.prepare(
        "SELECT l.id, l.kind, f.project_id, f.number, t.number
         FROM issue_link l JOIN issue f ON f.id = l.from_issue_id JOIN issue t ON t.id = l.to_issue_id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, i64>(4)?,
        ))
    })?;
    for row in rows {
        let (id, kind, project, from, to) = row?;
        s.links.insert(id, link_snap(&kind, project, from, to));
    }

    let mut stmt =
        conn.prepare("SELECT id, issue_id, parent_id, author_id, edited, deleted FROM comment")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            CommentSnap {
                issue_id: r.get(1)?,
                parent: r.get(2)?,
                author: r.get(3)?,
                mentions: Vec::new(),
                edited: r.get::<_, Option<i64>>(4)?.is_some(),
                deleted: r.get::<_, Option<i64>>(5)?.is_some(),
            },
        ))
    })?;
    for row in rows {
        let (id, comment) = row?;
        s.comments.insert(id, comment);
    }
    let mut stmt = conn.prepare(
        "SELECT m.comment_id, u.name FROM comment_mention m JOIN user u ON u.id = m.user_id
         ORDER BY m.comment_id, m.position",
    )?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
        let (comment, name) = row?;
        if let Some(comment) = s.comments.get_mut(&comment) {
            comment.mentions.push(name);
        }
    }
    visible(&mut s.comments);

    let mut stmt = conn.prepare(
        "SELECT id, project_id, parent_id, title, archived, revision, length(body) FROM document",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            DocSnap {
                project_id: r.get(1)?,
                parent: r.get(2)?,
                title: r.get(3)?,
                archived: r.get::<_, i64>(4)? != 0,
                revision: r.get(5)?,
                chars: r.get(6)?,
            },
        ))
    })?;
    for row in rows {
        let (id, doc) = row?;
        s.docs.insert(id, doc);
    }
    let mut stmt = conn.prepare(
        "SELECT l.id, l.document_id, CASE WHEN l.issue_id IS NULL THEN 'initiative' ELSE 'issue' END,
                COALESCE(i.number, l.initiative_id)
         FROM document_link l LEFT JOIN issue i ON i.id = l.issue_id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            (r.get(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?),
        ))
    })?;
    for row in rows {
        let (id, value) = row?;
        s.doc_links.insert(id, value);
    }

    let mut stmt = conn.prepare(
        "SELECT a.id, u.name, a.user_id, a.on_assign, a.on_mention, a.enabled, a.max_concurrent,
                a.timeout_seconds, a.placement, a.tool
         FROM agent a JOIN user u ON u.id = a.user_id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            AgentSnap {
                name: r.get(1)?,
                user_id: r.get(2)?,
                on_assign: r.get::<_, i64>(3)? != 0,
                on_mention: r.get::<_, i64>(4)? != 0,
                enabled: r.get::<_, i64>(5)? != 0,
                max_concurrent: r.get(6)?,
                timeout_seconds: r.get(7)?,
                projects: Vec::new(),
                placement: r.get(8)?,
                tool: r.get(9)?,
            },
        ))
    })?;
    for row in rows {
        let (id, agent) = row?;
        s.agents.insert(id, agent);
    }
    let mut stmt = conn.prepare(
        "SELECT ap.agent_id, p.key FROM agent_project ap JOIN project p ON p.id = ap.project_id
         ORDER BY ap.agent_id, p.key",
    )?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
        let (agent, key) = row?;
        if let Some(agent) = s.agents.get_mut(&agent) {
            agent.projects.push(key);
        }
    }

    let mut stmt = conn.prepare("SELECT id, length(rules) FROM project WHERE rules IS NOT NULL")?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
        let (project, chars) = row?;
        if chars > 0 {
            s.rules.insert(project, chars);
        }
    }
    let mut stmt = conn.prepare(
        "SELECT t.agent_id, p.key, t.issue_type_id, length(t.body)
         FROM prompt_template t JOIN project p ON p.id = t.project_id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            (
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ),
            r.get::<_, i64>(3)?,
        ))
    })?;
    for row in rows {
        let (scope, chars) = row?;
        s.templates.insert(scope, chars);
    }
    let mut stmt = conn.prepare(
        "SELECT r.id, r.agent_id, r.project_id, i.number, r.status, r.branch
         FROM run r JOIN issue i ON i.id = r.issue_id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            (
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
            ),
        ))
    })?;
    for row in rows {
        let (id, run) = row?;
        s.runs.insert(id, run);
    }
    let mut stmt = conn.prepare("SELECT id, outcome FROM run WHERE outcome IS NOT NULL")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (id, outcome) = row?;
        s.run_outcomes.insert(id, outcome);
    }
    let mut stmt = conn.prepare("SELECT id, worker_id FROM run WHERE worker_id IS NOT NULL")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
    for row in rows {
        let (id, worker) = row?;
        s.run_workers.insert(id, worker);
    }
    let mut stmt = conn.prepare(
        "SELECT id, agent_id, name, status, instructions_version FROM agent_context
         WHERE project_owned = 0",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?),
        ))
    })?;
    for row in rows {
        let (id, context) = row?;
        s.contexts.insert(id, context);
    }
    let mut stmt =
        conn.prepare("SELECT id, project_id, name, enabled, trigger_kind FROM automation")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?),
        ))
    })?;
    for row in rows {
        let (id, rule) = row?;
        s.automations.insert(id, rule);
    }
    let mut stmt = conn.prepare("SELECT id, project_id, name, enabled, version FROM workflow")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?),
        ))
    })?;
    for row in rows {
        let (id, workflow) = row?;
        s.workflows.insert(id, workflow);
    }
    let mut stmt = conn.prepare("SELECT id, project_id, name, enabled FROM webhook")?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, i64>(0)?, (r.get(1)?, r.get(2)?, r.get(3)?)))
    })?;
    for row in rows {
        let (id, hook) = row?;
        s.webhooks.insert(id, hook);
    }
    let mut stmt = conn.prepare("SELECT id, name, title FROM dashboard")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, (r.get(1)?, r.get(2)?))))?;
    for row in rows {
        let (id, dashboard) = row?;
        s.dashboards.insert(id, dashboard);
    }
    let mut stmt = conn.prepare("SELECT id, name, version, enabled, permissions FROM extension")?;
    let rows = stmt.query_map([], |r| {
        let permissions: String = r.get(4)?;
        let permissions: Vec<String> = serde_json::from_str(&permissions).map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(err))
        })?;
        Ok((
            r.get::<_, i64>(0)?,
            (r.get(1)?, r.get(2)?, r.get(3)?, permissions),
        ))
    })?;
    for row in rows {
        let (id, extension) = row?;
        s.extensions.insert(id, extension);
    }
    let mut stmt = conn.prepare(
        "SELECT id, repo_path IS NOT NULL, base_branch IS NOT NULL FROM project
         WHERE repo_path IS NOT NULL OR base_branch IS NOT NULL",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, (r.get(1)?, r.get(2)?))))?;
    for row in rows {
        let (id, flags) = row?;
        s.repos.insert(id, flags);
    }
    let mut stmt = conn
        .prepare("SELECT id, notes_document_id FROM project WHERE notes_document_id IS NOT NULL")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
    for row in rows {
        let (id, document) = row?;
        s.notes.insert(id, document);
    }
    let mut stmt = conn.prepare("SELECT id, issue_id, state FROM change")?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, i64>(0)?, (r.get(1)?, r.get(2)?, Vec::new())))
    })?;
    for row in rows {
        let (id, change) = row?;
        s.changes.insert(id, change);
    }
    let mut stmt = conn.prepare("SELECT change_id, id FROM change_revision ORDER BY id")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
    for row in rows {
        let (change, revision) = row?;
        if let Some(entry) = s.changes.get_mut(&change) {
            entry.2.push(revision);
        }
    }
    let mut stmt = conn.prepare("SELECT id, change_id, revision_id, state FROM review")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            (r.get(1)?, r.get(2)?, r.get(3)?, Vec::new(), Vec::new()),
        ))
    })?;
    for row in rows {
        let (id, review) = row?;
        s.reviews.insert(id, review);
    }
    let mut stmt =
        conn.prepare("SELECT review_id, user_id FROM review_reviewer ORDER BY review_id, user_id")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
    for row in rows {
        let (review, user) = row?;
        if let Some(entry) = s.reviews.get_mut(&review) {
            entry.3.push(user);
        }
    }
    let mut stmt = conn.prepare("SELECT review_id, id FROM review_decision ORDER BY id")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
    for row in rows {
        let (review, decision) = row?;
        if let Some(entry) = s.reviews.get_mut(&review) {
            entry.4.push(decision);
        }
    }
    Ok(s)
}

const MAX_DIFFS_PER_KIND: usize = 5;

fn diff_map<K: Debug + Ord, V: Debug + PartialEq>(
    kind: &str,
    from_log: &BTreeMap<K, V>,
    from_tables: &BTreeMap<K, V>,
    out: &mut Vec<String>,
) {
    let mut found = 0;
    let mut note = |line: String| {
        found += 1;
        if found <= MAX_DIFFS_PER_KIND {
            out.push(line);
        }
    };
    for (id, expected) in from_log {
        match from_tables.get(id) {
            None => note(format!("{kind} {id:?}: the log has it, the tables do not")),
            Some(actual) if actual != expected => note(format!(
                "{kind} {id:?}: the log says {expected:?}, the tables say {actual:?}"
            )),
            Some(_) => {}
        }
    }
    for id in from_tables.keys().filter(|id| !from_log.contains_key(id)) {
        note(format!(
            "{kind} {id:?}: the tables have it, the log does not"
        ));
    }
    if found > MAX_DIFFS_PER_KIND {
        out.push(format!(
            "{kind}: {} more differences",
            found - MAX_DIFFS_PER_KIND
        ));
    }
}

/// The differences between the model the log produces and the one the tables
/// hold, a few per entity kind; empty when they agree.
pub fn diff(from_log: &Snapshot, from_tables: &Snapshot) -> Vec<String> {
    let mut out = Vec::new();
    diff_map(
        "project",
        &from_log.projects,
        &from_tables.projects,
        &mut out,
    );
    diff_map(
        "columns of project",
        &from_log.columns,
        &from_tables.columns,
        &mut out,
    );
    diff_map("issue type", &from_log.types, &from_tables.types, &mut out);
    diff_map("label", &from_log.labels, &from_tables.labels, &mut out);
    diff_map("issue", &from_log.issues, &from_tables.issues, &mut out);
    diff_map("cycle", &from_log.cycles, &from_tables.cycles, &mut out);
    diff_map(
        "cycle card",
        &from_log.cycle_cards,
        &from_tables.cycle_cards,
        &mut out,
    );
    diff_map(
        "initiative",
        &from_log.initiatives,
        &from_tables.initiatives,
        &mut out,
    );
    diff_map(
        "initiative requirement",
        &from_log.requirements,
        &from_tables.requirements,
        &mut out,
    );
    diff_map(
        "requirement order of initiative",
        &from_log.requirement_order,
        &from_tables.requirement_order,
        &mut out,
    );
    diff_map(
        "initiative link",
        &from_log.initiative_links,
        &from_tables.initiative_links,
        &mut out,
    );
    diff_map("link", &from_log.links, &from_tables.links, &mut out);
    diff_map(
        "comment",
        &from_log.comments,
        &from_tables.comments,
        &mut out,
    );
    diff_map("document", &from_log.docs, &from_tables.docs, &mut out);
    diff_map(
        "document link",
        &from_log.doc_links,
        &from_tables.doc_links,
        &mut out,
    );
    diff_map("agent", &from_log.agents, &from_tables.agents, &mut out);
    diff_map(
        "rules length of project",
        &from_log.rules,
        &from_tables.rules,
        &mut out,
    );
    diff_map(
        "prompt template (agent, project, issue type)",
        &from_log.templates,
        &from_tables.templates,
        &mut out,
    );
    diff_map("run", &from_log.runs, &from_tables.runs, &mut out);
    diff_map(
        "run outcome",
        &from_log.run_outcomes,
        &from_tables.run_outcomes,
        &mut out,
    );
    diff_map(
        "run worker",
        &from_log.run_workers,
        &from_tables.run_workers,
        &mut out,
    );
    diff_map(
        "context",
        &from_log.contexts,
        &from_tables.contexts,
        &mut out,
    );
    diff_map(
        "automation",
        &from_log.automations,
        &from_tables.automations,
        &mut out,
    );
    diff_map(
        "workflow",
        &from_log.workflows,
        &from_tables.workflows,
        &mut out,
    );
    diff_map(
        "webhook",
        &from_log.webhooks,
        &from_tables.webhooks,
        &mut out,
    );
    diff_map(
        "dashboard",
        &from_log.dashboards,
        &from_tables.dashboards,
        &mut out,
    );
    diff_map("change", &from_log.changes, &from_tables.changes, &mut out);
    diff_map("review", &from_log.reviews, &from_tables.reviews, &mut out);
    diff_map(
        "extension",
        &from_log.extensions,
        &from_tables.extensions,
        &mut out,
    );
    diff_map(
        "repository settings of project",
        &from_log.repos,
        &from_tables.repos,
        &mut out,
    );
    diff_map(
        "pinned notes of project",
        &from_log.notes,
        &from_tables.notes,
        &mut out,
    );
    out
}
