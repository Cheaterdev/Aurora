//! Where a review comment's line sits in a newer revision of the change.
//!
//! An anchor names a line of one revision's diff against its run's base. When
//! a newer revision arrives, the diff between the two revisions (the same
//! cached [`ChangeDiff`] the Changes tab shows) says what happened to that
//! line: unchanged lines carry over to their new number, changed or removed
//! ones are outdated and stay readable at the revision they were written on.
//! Walking one file's hunks is cheap, and the diff itself is cached per pair.

use aurora_store::review_comments::{Anchor, Side};
use serde::Serialize;

use super::diff::{ChangeDiff, Note};

/// Why an anchor no longer names a line of the newer revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outdated {
    /// The line itself was changed or removed.
    Changed,
    /// The file was deleted.
    Deleted,
    /// The file's part of the diff is binary, too large or cut, so the line
    /// cannot be followed.
    TooLarge,
    /// A removed line of a revision with another base, or of a file changed
    /// again: the base side cannot be followed through the revision diff.
    BaseMoved,
    /// The diff between the two revisions could not be made.
    NoDiff,
}

impl Outdated {
    pub fn text(self) -> &'static str {
        match self {
            Outdated::Changed => "The line changed in a later revision.",
            Outdated::Deleted => "The file was deleted in a later revision.",
            Outdated::TooLarge => {
                "The later revision's diff is too large to follow this line, so it is marked outdated."
            }
            Outdated::BaseMoved => "The removed line cannot be followed into the later revision.",
            Outdated::NoDiff => {
                "The diff to the later revision cannot be made, so this line cannot be followed."
            }
        }
    }
}

/// What became of an anchor in the newer revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "placement")]
pub enum Placement {
    /// The same line, maybe at another number or in a renamed file.
    Carried {
        anchor: Anchor,
    },
    Outdated {
        why: Outdated,
    },
}

/// Follows `anchor`, written on the revision `diff` starts from, into the
/// revision it ends at. `same_base` says the two revisions' runs started from
/// the same base, which a removed (old side) line needs to carry over.
pub fn carry(diff: &ChangeDiff, anchor: &Anchor, same_base: bool) -> Placement {
    let file = diff
        .files
        .iter()
        .find(|f| f.path == anchor.path && f.status != "added")
        .or_else(|| {
            diff.files
                .iter()
                .find(|f| f.status == "renamed" && f.from.as_deref() == Some(&anchor.path))
        });
    let outdated = |why| Placement::Outdated { why };
    let Some(file) = file else {
        // Untouched between the two revisions.
        if anchor.side == Side::Old && !same_base {
            return outdated(Outdated::BaseMoved);
        }
        return Placement::Carried {
            anchor: anchor.clone(),
        };
    };
    if file.status == "deleted" {
        return outdated(Outdated::Deleted);
    }
    if anchor.side == Side::Old {
        // The base side of the newer revision's diff is its own base; once the
        // file changed again the removed line's place there is unknown.
        return outdated(Outdated::BaseMoved);
    }
    if file.binary {
        return outdated(Outdated::Changed);
    }
    if matches!(file.note, Some(Note::TooLarge | Note::Cut)) {
        return outdated(Outdated::TooLarge);
    }
    let moved = |line: i64| Placement::Carried {
        anchor: Anchor {
            path: file.path.clone(),
            side: Side::New,
            line,
        },
    };
    let Some(patch) = file.patch.as_deref() else {
        // A move or a mode change without content changes.
        return moved(anchor.line);
    };
    match follow(patch, anchor.line) {
        Some(line) => moved(line),
        None => outdated(Outdated::Changed),
    }
}

/// The new number of old line `line` through a file's hunks, `None` when the
/// hunks remove it.
fn follow(patch: &str, line: i64) -> Option<i64> {
    // The numbers the next line of each side would have; their difference is
    // the shift of every unchanged line up to the next hunk.
    let (mut old, mut new) = (1i64, 1i64);
    for text in patch.lines() {
        match text.as_bytes().first() {
            Some(b'@') => {
                let Some((o, n)) = hunk_starts(text) else {
                    continue;
                };
                if line < o {
                    break;
                }
                (old, new) = (o, n);
            }
            Some(b'+') => new += 1,
            Some(b'-') => {
                if old == line {
                    return None;
                }
                old += 1;
            }
            Some(b'\\') => {}
            _ => {
                if old == line {
                    return Some(new);
                }
                old += 1;
                new += 1;
            }
        }
    }
    Some(line + (new - old))
}

/// The first old and new line numbers a hunk header `@@ -12,7 +14,8 @@`
/// covers. A side of length 0 names the line the hunk comes after, so its
/// first line is the next one.
fn hunk_starts(header: &str) -> Option<(i64, i64)> {
    let rest = header.strip_prefix("@@ -")?;
    let (old, rest) = rest.split_once(" +")?;
    let new = rest.split(' ').next()?;
    let side = |range: &str| -> Option<i64> {
        let (start, len) = match range.split_once(',') {
            Some((start, len)) => (start.parse::<i64>().ok()?, len.parse::<i64>().ok()?),
            None => (range.parse::<i64>().ok()?, 1),
        };
        Some(if len == 0 { start + 1 } else { start })
    };
    Some((side(old)?, side(new)?))
}

#[cfg(test)]
mod tests;
