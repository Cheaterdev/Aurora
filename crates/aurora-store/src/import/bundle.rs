//! The import bundle (`docs/import.md`): its types and the checks that need no
//! database.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::StoreError;
use crate::initiatives::InitiativeStatus;
use crate::issues::Priority;
use crate::links::LinkKind;
use crate::projects::{StateType, invalid};

pub const FORMAT: &str = "aurora-import";
pub const VERSION: i64 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bundle {
    pub format: String,
    pub version: i64,
    /// Names where the data came from; source ids are unique within it.
    pub source: String,
    pub project: BundleProject,
    pub columns: Vec<BundleColumn>,
    pub types: Vec<BundleType>,
    #[serde(default)]
    pub labels: Vec<BundleLabel>,
    #[serde(default)]
    pub initiatives: Vec<BundleInitiative>,
    #[serde(default)]
    pub issues: Vec<BundleIssue>,
    #[serde(default)]
    pub links: Vec<BundleLink>,
    #[serde(default)]
    pub comments: Vec<BundleComment>,
    #[serde(default)]
    pub documents: Vec<BundleDocument>,
    #[serde(default)]
    pub attachments: Vec<BundleAttachment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleProject {
    pub key: String,
    pub name: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleColumn {
    pub id: String,
    pub name: String,
    pub state_type: StateType,
    pub wip_limit: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleType {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleLabel {
    pub id: String,
    pub name: String,
    pub color: Option<String>,
    pub group: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleInitiative {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub status: Option<InitiativeStatus>,
    pub target_date: Option<String>,
    pub created: i64,
    pub updated: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleIssue {
    pub id: String,
    pub number: i64,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(rename = "type")]
    pub issue_type: String,
    pub column: String,
    #[serde(default)]
    pub labels: Vec<String>,
    /// A user name or email address of the source.
    pub assignee: Option<String>,
    pub priority: Option<Priority>,
    pub start_date: Option<String>,
    pub due_date: Option<String>,
    pub estimate_points: Option<f64>,
    pub estimate_minutes: Option<i64>,
    /// The parent's number.
    pub parent: Option<i64>,
    pub initiative: Option<String>,
    pub created: i64,
    pub updated: i64,
    #[serde(default)]
    pub archived: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleLink {
    pub kind: LinkKind,
    pub from: i64,
    pub to: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleComment {
    pub id: String,
    /// The issue's number.
    pub issue: i64,
    pub author: String,
    pub body: String,
    pub created: i64,
    pub updated: Option<i64>,
    pub reply_to: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleDocument {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub markdown: String,
    pub parent: Option<String>,
    pub created: i64,
    pub updated: i64,
    /// Numbers of linked issues.
    #[serde(default)]
    pub issues: Vec<i64>,
    /// Ids of linked initiatives.
    #[serde(default)]
    pub initiatives: Vec<String>,
}

/// Metadata only: files are not downloaded or stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleAttachment {
    pub issue: Option<i64>,
    pub name: String,
    pub size: Option<i64>,
    pub url: Option<String>,
}

/// Reads and checks a bundle.
pub fn parse(text: &str) -> Result<Bundle, StoreError> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| invalid(format!("not valid JSON: {e}")))?;
    // Checked first, so that a newer bundle is not reported as an unknown field.
    if value["format"] != FORMAT {
        return Err(invalid(format!("format must be \"{FORMAT}\"")));
    }
    if value["version"] != VERSION {
        return Err(invalid(format!(
            "version {} is not supported; this build reads version {VERSION}",
            value["version"]
        )));
    }
    // From the text, not the value: the error then has a line and a column.
    let bundle: Bundle =
        serde_json::from_str(text).map_err(|e| invalid(format!("bad bundle: {e}")))?;
    bundle.validate()?;
    Ok(bundle)
}

fn unique<'a>(
    what: &str,
    ids: impl Iterator<Item = &'a str>,
) -> Result<BTreeSet<&'a str>, StoreError> {
    let mut seen = BTreeSet::new();
    for id in ids {
        if id.is_empty() {
            return Err(invalid(format!("a {what} has an empty id")));
        }
        if !seen.insert(id) {
            return Err(invalid(format!("{what} id {id} appears twice")));
        }
    }
    Ok(seen)
}

fn known<T: Ord + std::fmt::Display>(
    set: &BTreeSet<T>,
    id: T,
    owner: impl std::fmt::Display,
    what: &str,
) -> Result<(), StoreError> {
    if set.contains(&id) {
        Ok(())
    } else {
        Err(invalid(format!(
            "{owner} refers to {what} {id}, which is not in the bundle"
        )))
    }
}

/// The number of steps from each entry up to a root; a loop is refused.
pub(super) fn depths<K: Ord + Copy + std::fmt::Display>(
    what: &str,
    parents: &BTreeMap<K, Option<K>>,
) -> Result<BTreeMap<K, usize>, StoreError> {
    let mut found = BTreeMap::new();
    for &id in parents.keys() {
        let mut depth = 0;
        let mut at = id;
        while let Some(Some(parent)) = parents.get(&at) {
            at = *parent;
            depth += 1;
            if depth > parents.len() {
                return Err(invalid(format!("the parents of {what} {id} form a loop")));
            }
        }
        found.insert(id, depth);
    }
    Ok(found)
}

impl Bundle {
    /// Ids are unique, every reference resolves and no parent chain loops.
    pub fn validate(&self) -> Result<(), StoreError> {
        if self.source.trim().is_empty() {
            return Err(invalid("source must not be empty"));
        }
        if self.columns.is_empty() {
            return Err(invalid("a project needs at least one column"));
        }
        let columns = unique("column", self.columns.iter().map(|c| c.id.as_str()))?;
        let types = unique("type", self.types.iter().map(|t| t.id.as_str()))?;
        let labels = unique("label", self.labels.iter().map(|l| l.id.as_str()))?;
        let initiatives = unique("initiative", self.initiatives.iter().map(|i| i.id.as_str()))?;
        unique("issue", self.issues.iter().map(|i| i.id.as_str()))?;
        let comments = unique("comment", self.comments.iter().map(|c| c.id.as_str()))?;
        let documents = unique("document", self.documents.iter().map(|d| d.id.as_str()))?;

        let mut numbers = BTreeSet::new();
        for issue in &self.issues {
            if issue.number < 1 || issue.number == i64::MAX {
                return Err(invalid(format!(
                    "issue number {} is out of range",
                    issue.number
                )));
            }
            if !numbers.insert(issue.number) {
                return Err(invalid(format!(
                    "issue number {} appears twice",
                    issue.number
                )));
            }
        }
        for issue in &self.issues {
            let owner = format!("issue {}", issue.number);
            known(&columns, issue.column.as_str(), &owner, "column")?;
            known(&types, issue.issue_type.as_str(), &owner, "type")?;
            for label in &issue.labels {
                known(&labels, label.as_str(), &owner, "label")?;
            }
            if let Some(id) = &issue.initiative {
                known(&initiatives, id.as_str(), &owner, "initiative")?;
            }
            if let Some(parent) = issue.parent {
                known(&numbers, parent, &owner, "parent issue")?;
            }
        }
        for link in &self.links {
            if link.from == link.to {
                return Err(invalid(format!("issue {} is linked to itself", link.from)));
            }
            known(&numbers, link.from, "a link", "issue")?;
            known(&numbers, link.to, "a link", "issue")?;
        }
        let issue_of: BTreeMap<&str, i64> = self
            .comments
            .iter()
            .map(|c| (c.id.as_str(), c.issue))
            .collect();
        for comment in &self.comments {
            let owner = format!("comment {}", comment.id);
            known(&numbers, comment.issue, &owner, "issue")?;
            if let Some(parent) = &comment.reply_to {
                known(&comments, parent.as_str(), &owner, "comment")?;
                if issue_of.get(parent.as_str()) != Some(&comment.issue) {
                    return Err(invalid(format!("{owner} replies across issues")));
                }
            }
        }
        for document in &self.documents {
            let owner = format!("document {}", document.id);
            if let Some(parent) = &document.parent {
                known(&documents, parent.as_str(), &owner, "document")?;
            }
            for number in &document.issues {
                known(&numbers, *number, &owner, "issue")?;
            }
            for id in &document.initiatives {
                known(&initiatives, id.as_str(), &owner, "initiative")?;
            }
        }
        depths(
            "issue",
            &self.issues.iter().map(|i| (i.number, i.parent)).collect(),
        )?;
        depths(
            "comment",
            &self
                .comments
                .iter()
                .map(|c| (c.id.as_str(), c.reply_to.as_deref()))
                .collect(),
        )?;
        depths(
            "document",
            &self
                .documents
                .iter()
                .map(|d| (d.id.as_str(), d.parent.as_deref()))
                .collect(),
        )?;
        Ok(())
    }
}
