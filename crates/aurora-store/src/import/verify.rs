//! Compares a bundle with the database.

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;

use super::{Bundle, BundleLink, source_key};
use crate::StoreError;
use crate::documents::DocumentTarget;
use crate::links::LinkKind;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct VerifyCount {
    pub expected: usize,
    pub found: usize,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Verification {
    pub project: String,
    /// issues, links, comments, documents
    pub counts: BTreeMap<&'static str, VerifyCount>,
    /// Issue numbers of the bundle that the project lacks.
    pub missing_numbers: Vec<i64>,
}

impl Verification {
    pub fn matches(&self) -> bool {
        self.missing_numbers.is_empty() && self.counts.values().all(|c| c.expected == c.found)
    }
}

pub(super) fn link_id(
    conn: &Connection,
    project_id: i64,
    link: &BundleLink,
) -> Result<Option<i64>, StoreError> {
    // `relates` has no direction.
    let either = link.kind == LinkKind::Relates;
    Ok(conn
        .query_row(
            "SELECT l.id FROM issue_link l
             JOIN issue f ON f.id = l.from_issue_id JOIN issue t ON t.id = l.to_issue_id
             WHERE f.project_id = ?1 AND l.kind = ?2
               AND ((f.number = ?3 AND t.number = ?4)
                    OR (?5 AND f.number = ?4 AND t.number = ?3))",
            params![
                project_id,
                if either { "relates" } else { "blocks" },
                link.from,
                link.to,
                either
            ],
            |r| r.get(0),
        )
        .optional()?)
}

pub(super) fn document_linked(
    conn: &Connection,
    project_id: i64,
    document: i64,
    target: DocumentTarget,
) -> Result<bool, StoreError> {
    let (sql, value) = match target {
        DocumentTarget::Issue(number) => (
            "SELECT EXISTS (SELECT 1 FROM document_link l JOIN issue i ON i.id = l.issue_id
                            WHERE l.document_id = ?1 AND i.project_id = ?2 AND i.number = ?3)",
            number,
        ),
        DocumentTarget::Initiative(id) => (
            "SELECT EXISTS (SELECT 1 FROM document_link l
                            JOIN initiative i ON i.id = l.initiative_id
                            WHERE l.document_id = ?1 AND i.project_id = ?2 AND i.id = ?3)",
            id,
        ),
    };
    Ok(conn.query_row(sql, [document, project_id, value], |r| r.get(0))?)
}

/// [`verify`] on a database file, opened read-only and never migrated.
pub fn verify_file(path: &Path, bundle: &Bundle) -> Result<Verification, StoreError> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(crate::BUSY_TIMEOUT)?;
    // One snapshot for all the counts.
    let tx = conn.unchecked_transaction()?;
    verify(&tx, bundle)
}

/// Counts the bundle's issues, links, comments and documents that are in the
/// database. A project that was never imported has none of them.
pub fn verify(conn: &Connection, bundle: &Bundle) -> Result<Verification, StoreError> {
    let source = source_key(bundle);
    let project: Option<i64> = conn
        .query_row(
            "SELECT id FROM project WHERE key = ?1",
            [&bundle.project.key],
            |r| r.get(0),
        )
        .optional()?;
    let mut result = Verification {
        project: bundle.project.key.clone(),
        ..Verification::default()
    };
    let mut issues = VerifyCount {
        expected: bundle.issues.len(),
        found: 0,
    };
    let mut links = VerifyCount {
        expected: bundle.links.len(),
        found: 0,
    };
    let mut comments = VerifyCount {
        expected: bundle.comments.len(),
        found: 0,
    };
    let mut documents = VerifyCount {
        expected: bundle.documents.len(),
        found: 0,
    };
    for issue in &bundle.issues {
        let found = match project {
            Some(id) => conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM issue WHERE project_id = ?1 AND number = ?2)",
                [id, issue.number],
                |r| r.get(0),
            )?,
            None => false,
        };
        if found {
            issues.found += 1;
        } else {
            result.missing_numbers.push(issue.number);
        }
    }
    result.missing_numbers.sort_unstable();
    if let Some(project_id) = project {
        for link in &bundle.links {
            links.found += usize::from(link_id(conn, project_id, link)?.is_some());
        }
        let mut comment = conn.prepare(
            "SELECT EXISTS (SELECT 1 FROM import_source s
             JOIN comment m ON m.id = s.aurora_id JOIN issue i ON i.id = m.issue_id
             WHERE s.source = ?1 AND s.kind = 'comment' AND s.source_id = ?2
               AND i.project_id = ?3 AND i.number = ?4)",
        )?;
        for item in &bundle.comments {
            let found: bool = comment
                .query_row(params![source, item.id, project_id, item.issue], |r| {
                    r.get(0)
                })?;
            comments.found += usize::from(found);
        }
        let mut document = conn.prepare(
            "SELECT EXISTS (SELECT 1 FROM import_source s JOIN document d ON d.id = s.aurora_id
             WHERE s.source = ?1 AND s.kind = 'document' AND s.source_id = ?2
               AND d.project_id = ?3)",
        )?;
        for item in &bundle.documents {
            let found: bool =
                document.query_row(params![source, item.id, project_id], |r| r.get(0))?;
            documents.found += usize::from(found);
        }
    }
    result.counts = BTreeMap::from([
        ("issues", issues),
        ("links", links),
        ("comments", comments),
        ("documents", documents),
    ]);
    Ok(result)
}
