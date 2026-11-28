//! Reads one project from an It's a Plan server and turns it into a bundle.
//! The source's shapes are here and nowhere else; unknown fields of theirs are
//! ignored, and what the bundle cannot carry is counted in the [`Summary`].

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, anyhow, bail};
use aurora_store::import::{
    Bundle, BundleAttachment, BundleColumn, BundleComment, BundleDocument, BundleInitiative,
    BundleIssue, BundleLabel, BundleLink, BundleProject, BundleType, FORMAT, VERSION,
};
use aurora_store::initiatives::InitiativeStatus;
use aurora_store::issues::Priority;
use aurora_store::links::LinkKind;
use aurora_store::projects::StateType;
use aurora_store::{comments, documents, initiatives, issues};
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Value;

use super::client::Client;
use super::fit::{CUT_MARKER, cut, flatten, millis, timestamp};

/// Names where the data came from; source ids are unique within it.
const SOURCE: &str = "itsaplan";
const ISSUE_PAGE: usize = 500;
const PAGE: usize = 100;
/// The longest name Aurora takes for a column, type or label.
const MAX_NAME: usize = 100;

/// What was read, what went into the bundle and what could not.
#[derive(Debug, Default)]
pub struct Summary {
    /// Kind -> (read from the source, written to the bundle).
    pub counts: BTreeMap<&'static str, (usize, usize)>,
    /// Things left behind or changed, with how many.
    pub not_imported: BTreeMap<&'static str, usize>,
    /// One line for each object that was changed to fit.
    pub changed: Vec<String>,
    pub rate_limit_waits: u64,
}

impl Summary {
    fn count(&mut self, kind: &'static str, read: usize, written: usize) {
        let entry = self.counts.entry(kind).or_default();
        entry.0 += read;
        entry.1 += written;
    }

    fn lose(&mut self, what: &'static str, count: usize) {
        if count > 0 {
            *self.not_imported.entry(what).or_default() += count;
        }
    }

    /// `text` within `max` characters, noting a cut.
    fn fit(&mut self, what: &str, text: &str, max: usize, marker: &str) -> String {
        match cut(text, max, marker) {
            Some(short) => {
                self.lose("texts cut to Aurora's length limits", 1);
                self.changed
                    .push(format!("{what}: cut to {max} characters"));
                short
            }
            None => text.to_string(),
        }
    }

    /// A trimmed name or title of 1 to `max` characters.
    fn name(&mut self, what: &str, text: &str, max: usize) -> String {
        let text = text.trim();
        if text.is_empty() {
            self.changed.push(format!("{what}: empty name replaced"));
            return "(untitled)".into();
        }
        self.fit(what, text, max, "…").trim().to_string()
    }

    /// Like [`Summary::name`], and different from every name already `taken`:
    /// the importer would merge two objects of one name.
    fn unique_name(
        &mut self,
        what: &str,
        text: &str,
        max: usize,
        taken: &mut BTreeSet<String>,
    ) -> String {
        let base = self.name(what, text, max);
        let mut name = base.clone();
        let mut n = 1;
        while !taken.insert(name.to_lowercase()) {
            n += 1;
            let suffix = format!(" ({n})");
            let keep = max - suffix.chars().count();
            name = base.chars().take(keep).collect::<String>() + &suffix;
        }
        if n > 1 {
            self.changed
                .push(format!("{what}: renamed to {name}, the name was taken"));
        }
        name
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Setup {
    project: SourceProject,
    columns: Vec<SourceColumn>,
    #[serde(default)]
    issue_types: Vec<Named>,
    #[serde(default)]
    labels: Vec<SourceLabel>,
    #[serde(default)]
    label_groups: Vec<Named>,
    #[serde(default)]
    assignees: Vec<SourceUser>,
}

#[derive(Deserialize)]
struct SourceProject {
    key: String,
    name: String,
    description: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SourceColumn {
    id: i64,
    name: String,
    state_type: StateType,
    #[serde(default)]
    position: f64,
    wip_limit: Option<i64>,
}

#[derive(Deserialize)]
struct Named {
    id: i64,
    name: String,
    #[serde(default)]
    position: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SourceLabel {
    id: i64,
    group_id: Option<i64>,
    name: String,
    color: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SourceUser {
    user_id: String,
    name: String,
}

/// One row of the issue list.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueRow {
    id: i64,
    updated_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SourceIssue {
    id: i64,
    sequence_number: i64,
    title: String,
    description: Option<String>,
    type_id: Option<i64>,
    column_id: i64,
    #[serde(default)]
    label_ids: Vec<i64>,
    assignee_user_id: Option<String>,
    delegate_user_id: Option<String>,
    priority: Option<String>,
    start_date: Option<String>,
    due_date: Option<String>,
    estimate_points: Option<f64>,
    estimate_minutes: Option<i64>,
    logged_minutes: Option<i64>,
    cycle: Option<IgnoredAny>,
    parent_id: Option<i64>,
    initiative: Option<Id>,
    created_at: String,
    updated_at: String,
    archived_at: Option<String>,
    #[serde(default)]
    links: Vec<SourceLink>,
    #[serde(default)]
    checklists: Vec<IgnoredAny>,
    #[serde(default)]
    field_values: Vec<IgnoredAny>,
    #[serde(default)]
    watchers: Vec<IgnoredAny>,
}

#[derive(Deserialize)]
struct Id {
    id: i64,
}

#[derive(Deserialize)]
struct SourceLink {
    id: i64,
    kind: String,
    direction: String,
    issue: Id,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Feed {
    items: Vec<FeedItem>,
    next_cursor: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FeedItem {
    id: i64,
    kind: String,
    reply_to_id: Option<i64>,
    actor_name: Option<String>,
    body: Option<String>,
    created_at: String,
    edited_at: Option<String>,
    #[serde(default)]
    reactions: Vec<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SourceAttachment {
    filename: String,
    size_bytes: Option<i64>,
    url: Option<String>,
}

#[derive(Deserialize)]
struct InitiativePage {
    items: Vec<SourceInitiative>,
    total: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SourceInitiative {
    id: i64,
    title: String,
    description: Option<String>,
    status: Option<String>,
    target_date: Option<String>,
    start_date: Option<String>,
    priority: Option<Value>,
    owner_user_id: Option<String>,
    created_at: String,
    updated_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DocumentRow {
    id: i64,
    #[serde(default)]
    is_private: bool,
    archived_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SourceDocument {
    id: i64,
    parent_id: Option<i64>,
    title: String,
    content: Option<String>,
    created_at: String,
    updated_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinkedIssue {
    issue_id: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinkedInitiative {
    initiative_id: i64,
}

fn when(what: &str, text: &str) -> Result<i64> {
    millis(text).ok_or_else(|| anyhow!("{what} has a time this reader cannot read"))
}

/// A percent-encoded query value.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// The ids of all issues, archived ones included. The list has no offset: each
/// further page asks for what was updated no later than the oldest seen.
async fn issue_ids(client: &mut Client, project: &str) -> Result<BTreeSet<i64>> {
    let mut ids = BTreeSet::new();
    let mut before: Option<i64> = None;
    loop {
        let mut path =
            format!("/projects/{project}/issues?includeArchived=true&limit={ISSUE_PAGE}");
        if let Some(before) = before {
            path.push_str(&format!("&updatedTo={}", encode(&timestamp(before))));
        }
        let rows: Vec<IssueRow> = client.get(&path).await?;
        let full = rows.len() >= ISSUE_PAGE;
        let known = ids.len();
        let mut oldest = i64::MAX;
        for row in rows {
            oldest = oldest.min(when("an issue", &row.updated_at)?);
            ids.insert(row.id);
        }
        if !full {
            return Ok(ids);
        }
        if ids.len() == known {
            bail!(
                "GET {path}: more than {ISSUE_PAGE} issues share one update time, so the \
                 list cannot be paged through"
            );
        }
        // The filter is "before", so one millisecond more keeps the ties.
        before = Some(oldest + 1);
    }
}

struct People(BTreeMap<String, String>);

pub async fn read(client: &mut Client, project_ref: &str) -> Result<(Bundle, Summary)> {
    let mut summary = Summary::default();
    let project = encode(project_ref);
    let setup: Setup = client.get(&format!("/projects/{project}")).await?;
    let mut bundle = catalog(&setup, &mut summary);
    let people = People(
        setup
            .assignees
            .into_iter()
            .map(|u| (u.user_id, u.name))
            .collect(),
    );
    let initiative_ids = read_initiatives(client, &project, &mut bundle, &mut summary).await?;
    let numbers = read_issues(
        client,
        &project,
        &people,
        &initiative_ids,
        &mut bundle,
        &mut summary,
    )
    .await?;
    read_documents(
        client,
        &project,
        &numbers,
        &initiative_ids,
        &mut bundle,
        &mut summary,
    )
    .await?;
    summary.rate_limit_waits = client.waited;
    Ok((bundle, summary))
}

/// The project, its columns, types and labels.
fn catalog(setup: &Setup, summary: &mut Summary) -> Bundle {
    let mut columns: Vec<&SourceColumn> = setup.columns.iter().collect();
    columns.sort_by(|a, b| a.position.total_cmp(&b.position));
    let mut taken = BTreeSet::new();
    let columns: Vec<BundleColumn> = columns
        .into_iter()
        .map(|c| BundleColumn {
            id: format!("column:{}", c.id),
            name: summary.unique_name(&format!("column {}", c.id), &c.name, MAX_NAME, &mut taken),
            state_type: c.state_type,
            wip_limit: c.wip_limit,
        })
        .collect();
    let mut types: Vec<&Named> = setup.issue_types.iter().collect();
    types.sort_by(|a, b| a.position.total_cmp(&b.position));
    let mut taken = BTreeSet::new();
    let types: Vec<BundleType> = types
        .into_iter()
        .map(|t| BundleType {
            id: format!("type:{}", t.id),
            name: summary.unique_name(&format!("type {}", t.id), &t.name, MAX_NAME, &mut taken),
        })
        .collect();
    let groups: BTreeMap<i64, &str> = setup
        .label_groups
        .iter()
        .map(|g| (g.id, g.name.as_str()))
        .collect();
    let mut taken = BTreeSet::new();
    let labels: Vec<BundleLabel> = setup
        .labels
        .iter()
        .map(|l| {
            let what = format!("label {}", l.id);
            let color = l.color.clone().filter(|c| {
                c.len() == 7
                    && c.starts_with('#')
                    && c.bytes().skip(1).all(|b| b.is_ascii_hexdigit())
            });
            if l.color.is_some() && color.is_none() {
                summary.lose("label colours not written #rrggbb", 1);
            }
            BundleLabel {
                id: format!("label:{}", l.id),
                name: summary.unique_name(&what, &l.name, MAX_NAME, &mut taken),
                color,
                group: l
                    .group_id
                    .and_then(|g| groups.get(&g))
                    .map(ToString::to_string),
            }
        })
        .collect();
    summary.count("column", setup.columns.len(), columns.len());
    summary.count("type", setup.issue_types.len(), types.len());
    summary.count("label", setup.labels.len(), labels.len());
    summary.lose(
        "label groups (names noted in the bundle only)",
        setup.label_groups.len(),
    );
    summary.lose(
        "column WIP limits",
        columns.iter().filter(|c| c.wip_limit.is_some()).count(),
    );
    let description = setup.project.description.clone();
    summary.lose(
        "project description",
        usize::from(description.as_ref().is_some_and(|d| !d.is_empty())),
    );
    Bundle {
        format: FORMAT.into(),
        version: VERSION,
        source: SOURCE.into(),
        project: BundleProject {
            key: setup.project.key.clone(),
            name: setup.project.name.clone(),
            description,
        },
        columns,
        types,
        labels,
        initiatives: Vec::new(),
        issues: Vec::new(),
        links: Vec::new(),
        comments: Vec::new(),
        documents: Vec::new(),
        attachments: Vec::new(),
    }
}

async fn read_initiatives(
    client: &mut Client,
    project: &str,
    bundle: &mut Bundle,
    summary: &mut Summary,
) -> Result<BTreeSet<i64>> {
    let mut ids = BTreeSet::new();
    let mut taken = BTreeSet::new();
    let mut page = 1;
    loop {
        let found: InitiativePage = client
            .get(&format!(
                "/projects/{project}/initiatives?page={page}&pageSize={PAGE}"
            ))
            .await?;
        let empty = found.items.is_empty();
        for item in found.items {
            // A list that shifts between pages can show an entry twice.
            if !ids.insert(item.id) {
                continue;
            }
            let what = format!("initiative {}", item.id);
            let status = item.status.as_deref().map(|s| match s {
                "planned" => InitiativeStatus::Planned,
                "active" => InitiativeStatus::Active,
                "paused" => InitiativeStatus::Paused,
                "completed" => InitiativeStatus::Completed,
                "canceled" => InitiativeStatus::Canceled,
                _ => {
                    summary.lose("initiative statuses Aurora lacks (made planned)", 1);
                    InitiativeStatus::Planned
                }
            });
            summary.lose(
                "initiative owners",
                usize::from(item.owner_user_id.is_some()),
            );
            summary.lose(
                "initiative priorities",
                usize::from(item.priority.is_some()),
            );
            summary.lose(
                "initiative start dates",
                usize::from(item.start_date.is_some()),
            );
            let description = item.description.filter(|d| !d.is_empty()).map(|d| {
                summary.fit(
                    &format!("{what} description"),
                    &d,
                    initiatives::MAX_DESCRIPTION_CHARS,
                    CUT_MARKER,
                )
            });
            bundle.initiatives.push(BundleInitiative {
                id: format!("initiative:{}", item.id),
                name: summary.unique_name(
                    &what,
                    &item.title,
                    initiatives::MAX_NAME_CHARS,
                    &mut taken,
                ),
                description,
                status,
                target_date: item
                    .target_date
                    .and_then(|d| d.get(..10).map(str::to_string)),
                created: when(&what, &item.created_at)?,
                updated: when(&what, &item.updated_at)?,
            });
        }
        if empty || ids.len() >= found.total {
            break;
        }
        page += 1;
    }
    summary.count("initiative", ids.len(), bundle.initiatives.len());
    Ok(ids)
}

/// Reads every issue with its comments and attachments. Returns source issue
/// id -> number.
async fn read_issues(
    client: &mut Client,
    project: &str,
    people: &People,
    initiative_ids: &BTreeSet<i64>,
    bundle: &mut Bundle,
    summary: &mut Summary,
) -> Result<BTreeMap<i64, i64>> {
    let ids = issue_ids(client, project).await?;
    let mut numbers = BTreeMap::new();
    let mut parents = BTreeMap::new();
    // Source link id -> (kind, from, to) as source issue ids.
    let mut links: BTreeMap<i64, (String, i64, i64)> = BTreeMap::new();
    let types: BTreeSet<String> = bundle.types.iter().map(|t| t.id.clone()).collect();
    let labels: BTreeSet<String> = bundle.labels.iter().map(|l| l.id.clone()).collect();
    for &id in &ids {
        let issue: SourceIssue = client.get(&format!("/issues/{id}")).await?;
        let number = issue.sequence_number;
        let what = format!("issue {number}");
        numbers.insert(issue.id, number);
        parents.insert(issue.id, issue.parent_id);
        for link in issue.links {
            let (from, to) = match link.direction.as_str() {
                "inward" => (link.issue.id, issue.id),
                _ => (issue.id, link.issue.id),
            };
            links.insert(link.id, (link.kind, from, to));
        }
        let issue_type = match issue.type_id.map(|t| format!("type:{t}")) {
            Some(t) if types.contains(&t) => t,
            _ => {
                summary.lose("issues without a type (given the type Untyped)", 1);
                let fallback = "type:none".to_string();
                if !bundle.types.iter().any(|t| t.id == fallback) {
                    bundle.types.push(BundleType {
                        id: fallback.clone(),
                        name: "Untyped".into(),
                    });
                }
                fallback
            }
        };
        let known: Vec<String> = issue
            .label_ids
            .iter()
            .map(|l| format!("label:{l}"))
            .filter(|l| labels.contains(l))
            .collect();
        summary.lose(
            "issue labels not in the project's list",
            issue.label_ids.len() - known.len(),
        );
        let assignee = issue.assignee_user_id.and_then(|user| {
            let name = people.0.get(&user).cloned();
            if name.is_none() {
                summary.lose("assignees who are no longer members", 1);
            }
            name
        });
        let priority = issue.priority.as_deref().and_then(|p| match p {
            "urgent" => Some(Priority::Urgent),
            "high" => Some(Priority::High),
            "medium" => Some(Priority::Medium),
            "low" => Some(Priority::Low),
            _ => {
                summary.lose("priorities Aurora lacks", 1);
                None
            }
        });
        summary.lose("issue start dates", usize::from(issue.start_date.is_some()));
        summary.lose("issue due dates", usize::from(issue.due_date.is_some()));
        summary.lose(
            "issue estimates",
            usize::from(issue.estimate_points.is_some() || issue.estimate_minutes.is_some()),
        );
        summary.lose(
            "issues with logged time",
            usize::from(issue.logged_minutes.unwrap_or(0) > 0),
        );
        summary.lose(
            "issue cycle memberships",
            usize::from(issue.cycle.is_some()),
        );
        summary.lose(
            "issue delegates",
            usize::from(issue.delegate_user_id.is_some()),
        );
        summary.lose("checklists", issue.checklists.len());
        summary.lose("custom field values", issue.field_values.len());
        summary.lose("issue watchers", issue.watchers.len());
        let description = issue.description.unwrap_or_default();
        old_files(summary, &description);
        let title = summary.name(
            &format!("{what} title"),
            &issue.title,
            issues::MAX_TITLE_CHARS,
        );
        let description = summary.fit(
            &format!("{what} description"),
            &description,
            issues::MAX_DESCRIPTION_CHARS,
            CUT_MARKER,
        );
        let initiative = issue.initiative.and_then(|i| {
            let listed = initiative_ids.contains(&i.id);
            summary.lose(
                "issue initiatives not in the project's list",
                usize::from(!listed),
            );
            listed.then(|| format!("initiative:{}", i.id))
        });
        bundle.issues.push(BundleIssue {
            id: format!("issue:{}", issue.id),
            number,
            title,
            description,
            issue_type,
            column: format!("column:{}", issue.column_id),
            labels: known,
            assignee,
            priority,
            start_date: issue.start_date,
            due_date: issue.due_date,
            estimate_points: issue.estimate_points,
            estimate_minutes: issue.estimate_minutes,
            parent: None,
            initiative,
            created: when(&what, &issue.created_at)?,
            updated: when(&what, &issue.updated_at)?,
            archived: issue.archived_at.is_some(),
        });
        read_comments(client, id, number, bundle, summary).await?;
        let files: Vec<SourceAttachment> = client.get(&format!("/issues/{id}/attachments")).await?;
        summary.count("attachment", files.len(), files.len());
        summary.lose(
            "attachment files (only name, size and address)",
            files.len(),
        );
        bundle
            .attachments
            .extend(files.into_iter().map(|f| BundleAttachment {
                issue: Some(number),
                name: f.filename,
                size: f.size_bytes,
                url: f.url,
            }));
    }
    summary.count("issue", ids.len(), bundle.issues.len());
    bundle.issues.sort_by_key(|i| i.number);

    let outside = parents
        .values()
        .flatten()
        .filter(|p| !numbers.contains_key(p))
        .count();
    summary.lose("parents outside the project", outside);
    for parent in parents.values_mut() {
        *parent = parent.filter(|p| numbers.contains_key(p));
    }
    let deep = flatten(&mut parents, usize::try_from(issues::MAX_DEPTH)?);
    summary.lose("issues moved up to fit the nesting limit", deep.len());
    for id in &deep {
        summary
            .changed
            .push(format!("issue {}: parent changed", numbers[id]));
    }
    let parent_of: BTreeMap<i64, i64> = parents
        .iter()
        .filter_map(|(id, parent)| Some((numbers[id], numbers[&(*parent)?])))
        .collect();
    for issue in &mut bundle.issues {
        issue.parent = parent_of.get(&issue.number).copied();
    }

    let read = links.len();
    let mut seen = BTreeSet::new();
    for (kind, from, to) in links.into_values() {
        let (Some(&from), Some(&to)) = (numbers.get(&from), numbers.get(&to)) else {
            summary.lose("links to issues outside the project", 1);
            continue;
        };
        let kind = match kind.as_str() {
            "blocks" => LinkKind::Blocks,
            "relates" | "relates_to" | "related" => LinkKind::Relates,
            _ => {
                summary.lose("link kinds Aurora lacks (made relates)", 1);
                LinkKind::Relates
            }
        };
        // "relates" has no direction in Aurora.
        let key = match kind {
            LinkKind::Blocks | LinkKind::Duplicates => (true, from, to),
            LinkKind::Relates => (false, from.min(to), from.max(to)),
        };
        if from == to || !seen.insert(key) {
            summary.lose("links repeated or from an issue to itself", 1);
            continue;
        }
        bundle.links.push(BundleLink { kind, from, to });
    }
    summary.count("link", read, bundle.links.len());
    Ok(numbers)
}

/// Counts texts that point at files left on the old server.
fn old_files(summary: &mut Summary, markdown: &str) {
    summary.lose(
        "texts that show files kept on the old server",
        usize::from(markdown.contains("/attachments/") || markdown.contains("/assets/")),
    );
}

async fn read_comments(
    client: &mut Client,
    id: i64,
    number: i64,
    bundle: &mut Bundle,
    summary: &mut Summary,
) -> Result<()> {
    let mut found: BTreeMap<i64, FeedItem> = BTreeMap::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut path = format!("/issues/{id}/feed?filter=comments&order=asc&limit={PAGE}");
        if let Some(cursor) = &cursor {
            path.push_str(&format!("&cursor={}", encode(cursor)));
        }
        let feed: Feed = client.get(&path).await?;
        // A page counts top-level comments; their replies follow in the list.
        for item in feed.items {
            if item.kind == "comment" {
                found.insert(item.id, item);
            }
        }
        let next = feed.next_cursor.and_then(|value| match value {
            Value::Null => None,
            Value::String(text) => Some(text),
            other => Some(other.to_string()),
        });
        if next.is_none() {
            break;
        }
        if next == cursor {
            bail!("GET {path}: the next page is the same page");
        }
        cursor = next;
    }
    let ids: BTreeSet<i64> = found.keys().copied().collect();
    let read = found.len();
    for item in found.into_values() {
        let what = format!("comment {} on issue {number}", item.id);
        let author = item
            .actor_name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| "unknown".into());
        let body = item.body.unwrap_or_default();
        old_files(summary, &body);
        summary.lose("comment reactions", item.reactions.len());
        // Room for the header the importer adds for an unmapped author.
        let header = format!("[imported] {author}:\n").chars().count();
        let room = comments::MAX_BODY_CHARS.saturating_sub(header);
        let body = summary.fit(&what, body.trim(), room, CUT_MARKER);
        bundle.comments.push(BundleComment {
            id: format!("comment:{}", item.id),
            issue: number,
            author,
            body,
            created: when(&what, &item.created_at)?,
            updated: item.edited_at.map(|t| when(&what, &t)).transpose()?,
            reply_to: item
                .reply_to_id
                .filter(|r| ids.contains(r))
                .map(|r| format!("comment:{r}")),
        });
    }
    summary.count("comment", read, read);
    Ok(())
}

async fn read_documents(
    client: &mut Client,
    project: &str,
    numbers: &BTreeMap<i64, i64>,
    initiative_ids: &BTreeSet<i64>,
    bundle: &mut Bundle,
    summary: &mut Summary,
) -> Result<()> {
    let base = format!("/projects/{project}/documents");
    let rows: Vec<DocumentRow> = client.get(&base).await?;
    let archived: Vec<DocumentRow> = client.get(&format!("{base}?archived=true")).await?;
    summary.lose(
        "archived documents",
        archived.iter().filter(|d| d.archived_at.is_some()).count(),
    );
    let live: Vec<&DocumentRow> = rows.iter().filter(|d| d.archived_at.is_none()).collect();
    let mut parents = BTreeMap::new();
    let mut found = Vec::new();
    for row in &live {
        // Aurora's bundle cannot say "private", so everyone would see it.
        if row.is_private {
            summary.lose("private documents", 1);
            continue;
        }
        let document: SourceDocument = client.get(&format!("{base}/{}", row.id)).await?;
        let issues: Vec<LinkedIssue> = client.get(&format!("{base}/{}/issues", row.id)).await?;
        let linked: Vec<LinkedInitiative> = client
            .get(&format!("{base}/{}/initiatives", row.id))
            .await?;
        parents.insert(document.id, document.parent_id);
        found.push((document, issues, linked));
    }
    let lost = parents
        .values()
        .flatten()
        .filter(|p| !parents.contains_key(p))
        .count();
    summary.lose("document parents that were not imported", lost);
    let kept: BTreeSet<i64> = parents.keys().copied().collect();
    for parent in parents.values_mut() {
        *parent = parent.filter(|p| kept.contains(p));
    }
    let deep = flatten(&mut parents, usize::try_from(documents::MAX_DEPTH)?);
    summary.lose("documents moved up to fit the nesting limit", deep.len());
    for id in &deep {
        summary
            .changed
            .push(format!("document {id}: parent changed"));
    }
    for (document, issues, linked) in found {
        let what = format!("document {}", document.id);
        let markdown = document.content.unwrap_or_default();
        old_files(summary, &markdown);
        let linked_issues = issues.len();
        let issues: Vec<i64> = issues
            .iter()
            .filter_map(|l| numbers.get(&l.issue_id).copied())
            .collect();
        let linked_initiatives = linked.len();
        let initiatives: Vec<String> = linked
            .iter()
            .filter(|l| initiative_ids.contains(&l.initiative_id))
            .map(|l| format!("initiative:{}", l.initiative_id))
            .collect();
        summary.count(
            "document link",
            linked_issues + linked_initiatives,
            issues.len() + initiatives.len(),
        );
        summary.lose(
            "document links to objects outside the project",
            linked_issues + linked_initiatives - issues.len() - initiatives.len(),
        );
        bundle.documents.push(BundleDocument {
            id: format!("document:{}", document.id),
            title: summary.name(
                &format!("{what} title"),
                &document.title,
                documents::MAX_TITLE_CHARS,
            ),
            markdown: summary.fit(&what, &markdown, documents::MAX_BODY_CHARS, CUT_MARKER),
            parent: parents
                .get(&document.id)
                .copied()
                .flatten()
                .map(|p| format!("document:{p}")),
            created: when(&what, &document.created_at)?,
            updated: when(&what, &document.updated_at)?,
            issues,
            initiatives,
        });
    }
    summary.count("document", live.len(), bundle.documents.len());
    Ok(())
}
