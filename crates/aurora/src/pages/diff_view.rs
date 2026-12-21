//! A unified diff on the Changes tab: a file list that stays in view beside
//! the diff on a wide screen, and one collapsible block per file whose lines
//! carry their old and new numbers and a stable anchor (file, side, line
//! number) that a comment can point at. Works without script; all file text
//! goes through maud's escaping.

use maud::{Markup, html};

use super::runs_view::diffstat;
use crate::gitwork::diff::{ChangeDiff, FileDiff};

/// A file's anchor: `f-` and the 64-bit FNV-1a hash of its path in hex. The
/// same path gives the same anchor on every page, pair and process.
pub fn file_anchor(path: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in path.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("f-{hash:016x}")
}

/// A line's anchor: its file's, then `L` and the old line number for a
/// removed line, or `R` and the new line number for any other.
pub fn line_anchor(path: &str, side: Side, line: u64) -> String {
    let mark = match side {
        Side::Old => 'L',
        Side::New => 'R',
    };
    format!("{}-{mark}{line}", file_anchor(path))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Old,
    New,
}

impl Side {
    fn as_str(self) -> &'static str {
        match self {
            Side::Old => "old",
            Side::New => "new",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Hunk,
    Add,
    Del,
    Context,
    Note,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Hunk => "hunk",
            Kind::Add => "add",
            Kind::Del => "del",
            Kind::Context => "context",
            Kind::Note => "note",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Line<'a> {
    kind: Kind,
    old: Option<u64>,
    new: Option<u64>,
    text: &'a str,
}

impl Line<'_> {
    /// The side and number the line's anchor names, when it has one.
    fn anchor(&self) -> Option<(Side, u64)> {
        match (self.kind, self.old, self.new) {
            (Kind::Del, Some(old), _) => Some((Side::Old, old)),
            (Kind::Add | Kind::Context, _, Some(new)) => Some((Side::New, new)),
            _ => None,
        }
    }
}

/// The first old and new line numbers of a hunk header `@@ -12,7 +14,8 @@`.
fn hunk_starts(header: &str) -> Option<(u64, u64)> {
    let rest = header.strip_prefix("@@ -")?;
    let (old, rest) = rest.split_once(" +")?;
    let new = rest.split([',', ' ']).next()?;
    let old = old.split(',').next()?;
    Some((old.parse().ok()?, new.parse().ok()?))
}

/// The patch's lines with their numbers on each side.
fn numbered(patch: &str) -> Vec<Line<'_>> {
    let (mut old, mut new) = (0u64, 0u64);
    patch
        .lines()
        .map(|text| {
            let kind = match text.as_bytes().first() {
                Some(b'@') => Kind::Hunk,
                Some(b'+') => Kind::Add,
                Some(b'-') => Kind::Del,
                Some(b'\\') => Kind::Note,
                _ => Kind::Context,
            };
            let (at_old, at_new) = match kind {
                Kind::Hunk => {
                    if let Some((o, n)) = hunk_starts(text) {
                        (old, new) = (o, n);
                    }
                    (None, None)
                }
                Kind::Note => (None, None),
                Kind::Add => {
                    new += 1;
                    (None, Some(new - 1))
                }
                Kind::Del => {
                    old += 1;
                    (Some(old - 1), None)
                }
                Kind::Context => {
                    old += 1;
                    new += 1;
                    (Some(old - 1), Some(new - 1))
                }
            };
            Line {
                kind,
                old: at_old,
                new: at_new,
                text,
            }
        })
        .collect()
}

pub fn status_word(status: &str) -> &str {
    match status {
        "type_changed" => "type changed",
        other => other,
    }
}

fn file_name(file: &FileDiff) -> Markup {
    html! {
        @if let Some(from) = &file.from {
            span.diff-path { (from) } " \u{2192} "
        }
        span.diff-path { (file.path) }
    }
}

fn lines_count(file: &FileDiff) -> Markup {
    html! {
        @if file.binary {
            span.meta { "binary" }
        } @else {
            (diffstat(
                i64::try_from(file.added.unwrap_or(0)).unwrap_or(i64::MAX),
                i64::try_from(file.removed.unwrap_or(0)).unwrap_or(i64::MAX),
            ))
        }
    }
}

/// The files of the diff, each a link to its block; beside the diff on a
/// wide screen, above it on a narrow one.
fn file_list(diff: &ChangeDiff) -> Markup {
    html! {
        nav.diff-files aria-labelledby="diff-files-heading" {
            h3 #diff-files-heading { "Files (" (diff.files.len()) ")" }
            div.diff-tools data-script-only hidden {
                button.btn data-variant="outline" data-size="sm" type="button" data-diff="collapse" {
                    "Collapse all"
                }
                button.btn data-variant="outline" data-size="sm" type="button" data-diff="expand" {
                    "Expand all"
                }
            }
            ol {
                @for file in &diff.files {
                    li {
                        a href={ "#" (file_anchor(&file.path)) } { (file_name(file)) }
                        " "
                        span.meta { (status_word(file.status)) } " "
                        (lines_count(file))
                    }
                }
            }
        }
    }
}

fn line_row(path: &str, line: &Line<'_>) -> Markup {
    let anchor = line.anchor();
    html! {
        span.diff-line
            id=[anchor.map(|(side, n)| line_anchor(path, side, n))]
            data-kind=(line.kind.as_str())
            data-side=[anchor.map(|(side, _)| side.as_str())]
            data-line=[anchor.map(|(_, n)| n)] {
            span.diff-num data-n=[line.old] {}
            span.diff-num data-n=[line.new] {}
            span.diff-text { (line.text) }
        }
        "\n"
    }
}

fn file_block(diff: &ChangeDiff, at: usize, file: &FileDiff) -> Markup {
    let previous = at.checked_sub(1).and_then(|n| diff.files.get(n));
    let next = diff.files.get(at + 1);
    html! {
        details.diff-file #(file_anchor(&file.path)) data-path=(file.path) open {
            summary {
                (file_name(file))
                " "
                span.badge data-variant="secondary" { (status_word(file.status)) }
                " "
                (lines_count(file))
            }
            @if let Some(note) = file.note {
                p.meta.diff-note { (note.text()) }
            }
            @if let Some(patch) = &file.patch {
                div.diff-scroll tabindex="0" role="region" aria-label={ "Diff of " (file.path) } {
                    pre.diff {
                        code {
                            @for line in numbered(patch) {
                                (line_row(&file.path, &line))
                            }
                        }
                    }
                }
            } @else if file.note.is_none() {
                p.meta.diff-note { "No line changes." }
            }
            @if previous.is_some() || next.is_some() {
                p.diff-step {
                    @if let Some(previous) = previous {
                        a href={ "#" (file_anchor(&previous.path)) } rel="prev" { "Previous file" }
                    }
                    @if let Some(next) = next {
                        a href={ "#" (file_anchor(&next.path)) } rel="next" { "Next file" }
                    }
                }
            }
        }
    }
}

/// The file list and the files' blocks.
pub fn diff_files(diff: &ChangeDiff) -> Markup {
    html! {
        div.diff-layout {
            (file_list(diff))
            div.diff-body {
                @for (at, file) in diff.files.iter().enumerate() {
                    (file_block(diff, at, file))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_numbered_on_each_side_from_the_hunk_headers() {
        let patch = "@@ -3,3 +3,4 @@ fn x\n a\n-b\n+c\n+d\n e\n\\ No newline at end of file\n@@ -20 +21 @@\n-y\n+z\n";
        let lines = numbered(patch);
        let got: Vec<(&str, Option<u64>, Option<u64>)> = lines
            .iter()
            .map(|l| (l.kind.as_str(), l.old, l.new))
            .collect();
        assert_eq!(
            got,
            [
                ("hunk", None, None),
                ("context", Some(3), Some(3)),
                ("del", Some(4), None),
                ("add", None, Some(4)),
                ("add", None, Some(5)),
                ("context", Some(5), Some(6)),
                ("note", None, None),
                ("hunk", None, None),
                ("del", Some(20), None),
                ("add", None, Some(21)),
            ]
        );
        assert_eq!(lines[2].anchor(), Some((Side::Old, 4)));
        assert_eq!(lines[1].anchor(), Some((Side::New, 3)));
        assert_eq!(lines[0].anchor(), None);
    }

    #[test]
    fn a_new_file_starts_at_line_one() {
        let lines = numbered("@@ -0,0 +1,2 @@\n+a\n+b\n");
        assert_eq!(lines[1].new, Some(1));
        assert_eq!(lines[2].new, Some(2));
    }

    #[test]
    fn anchors_are_stable_and_name_the_file_side_and_line() {
        let a = line_anchor("src/main.rs", Side::Old, 12);
        assert_eq!(a, line_anchor("src/main.rs", Side::Old, 12));
        assert!(a.starts_with(&file_anchor("src/main.rs")) && a.ends_with("-L12"));
        assert_ne!(file_anchor("a.rs"), file_anchor("b.rs"));
        // FNV-1a of the empty path is its offset basis.
        assert_eq!(file_anchor(""), "f-cbf29ce484222325");
    }
}
