//! The history of a document: the window with its revisions, and one revision
//! with its text and what it changed. The window fetches a revision when it is
//! first picked; the same address is also a page of its own.

use aurora_store::documents::Revision;
use aurora_store::intake::{LineChange, line_changes, word_changes};
use maud::{Markup, html};

use super::data::{DocumentData, RevisionData};
use super::project_settings_view::head_text;
use super::time::when_tag;
use super::view::{Frame, document_crumbs, layout};
use super::window::{self, Window};
use super::{listing, shell};
use crate::markdown;

/// Unchanged lines kept around a change; the rest of a stretch is one line.
const AROUND: usize = 2;

pub(super) fn history_window(data: &DocumentData) -> Markup {
    let doc = &data.detail.document;
    // The text now is on the page behind, so the one before it is shown first.
    let shown = data
        .revisions
        .iter()
        .find(|r| r.number != doc.revision)
        .or(data.revisions.first())
        .map(|r| format!("r{}", r.number))
        .unwrap_or_default();
    let base = format!("/p/{}/documents/{}/history", data.project.key, doc.id);
    let list = html! {
        div.window-group.doc-revisions {
            p { "Revisions" }
            @for revision in &data.revisions {
                (window::line(&format!("r{}", revision.number), &shown, html! {
                    b { (revision.number) }
                    span {
                        (revision.author.as_deref().unwrap_or("unknown"))
                        small { (when_tag(revision.created)) }
                    }
                    @if revision.number == doc.revision {
                        span.badge data-variant="secondary" { "Current" }
                    }
                }))
            }
        }
    };
    window::window(&Window {
        id: "doc-history",
        label: &format!("History of {}", doc.title),
        size: None,
        open: false,
        about: window::about(
            listing::tile(listing::hue(doc.id), listing::ICON_DOC),
            &doc.title,
            html! { "History" },
        ),
        list,
        sections: html! {
            @for revision in &data.revisions {
                (window::fetched(
                    &format!("r{}", revision.number),
                    &format!("Revision {}", revision.number),
                    "Revisions",
                    &format!("{base}/{}", revision.number),
                    &shown,
                ))
            }
        },
        form: None,
    })
}

fn about(revision: &Revision) -> Markup {
    let chars = revision.body.chars().count();
    html! {
        (revision.author.as_deref().unwrap_or("unknown")) ", " (when_tag(revision.created))
        @if let Some(note) = &revision.note { " \u{b7} " (note) }
        " \u{b7} " (listing::count(chars, "character", "characters"))
    }
}

fn restore(data: &RevisionData) -> Markup {
    let doc = &data.detail.document;
    html! {
        @if data.revision.number == doc.revision {
            span.badge data-variant="secondary" { "Current" }
        } @else if !doc.archived {
            button.btn data-variant="outline" data-size="sm" type="button" data-action="restore-revision"
                data-revision=(data.revision.number) data-base-revision=(doc.revision) {
                (shell::icon(listing::ICON_ROTATE)) "Restore"
            }
        }
    }
}

/// The revision as the window shows it.
pub(super) fn revision_part(data: &RevisionData) -> Markup {
    let revision = &data.revision;
    html! {
        div.window-section data-part {
            (head_text(&format!("Revision {}", revision.number), about(revision), html! {
                div.window-tools { (restore(data)) }
            }))
            p.field-msg data-message role="alert" {}
            (content(data))
        }
    }
}

pub fn revision_page(data: &RevisionData) -> Markup {
    let key = data.project.key.as_str();
    let doc = &data.detail.document;
    let revision = &data.revision;
    let title = format!("{} revision {}", doc.title, revision.number);
    let mut frame = Frame::new(&title, "revision");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    frame.document_id = Some(doc.id);
    layout(
        &frame,
        html! {
            section.page {
                (document_crumbs(&data.project, &data.detail))
                nav.breadcrumb.crumbs aria-label="History" {
                    ol {
                        li { a href={ "/p/" (key) "/documents/" (doc.id) "#history" } { "History" } }
                        li aria-hidden="true" { "\u{a0}/\u{a0}" }
                        li { span aria-current="page" { "Revision " (revision.number) } }
                    }
                }
                div.issue-head { h1 { (revision.title) } (restore(data)) }
                p.meta { "Revision " (revision.number) " by " (about(revision)) }
                p.field-msg #page-msg role="alert" {}
                (content(data))
            }
        },
    )
}

/// The text of the revision and what it changed, one at a time.
fn content(data: &RevisionData) -> Markup {
    let revision = &data.revision;
    let id = format!("revision-{}", revision.number);
    let text = html! {
        section.markdown aria-label="Document" {
            @if revision.body.trim().is_empty() {
                p.meta { "Nothing was written yet." }
            } @else {
                (markdown::render(&revision.body))
            }
        }
    };
    let Some(before) = &data.before else {
        return text;
    };
    let tab = |name: &str, word: &str, on: bool| {
        html! {
            button type="button" role="tab" id={ (id) "-" (name) "-tab" } aria-controls={ (id) "-" (name) }
                aria-selected=(on) tabindex=(if on { "0" } else { "-1" }) { (word) }
        }
    };
    html! {
        div.tabs id=(id) {
            div role="tablist" aria-orientation="horizontal" {
                (tab("text", "Text", true))
                (tab("changes", "What it changed", false))
            }
            div role="tabpanel" id={ (id) "-text" } aria-labelledby={ (id) "-text-tab" } { (text) }
            div role="tabpanel" id={ (id) "-changes" } aria-labelledby={ (id) "-changes-tab" } hidden {
                (comparison(before, revision))
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Piece<'a> {
    Same(&'a str),
    /// This many unchanged lines that are not shown.
    Skipped(usize),
    /// The words of one changed line.
    Words(Vec<(LineChange, String)>),
}

fn comparison(before: &Revision, after: &Revision) -> Markup {
    let pieces = compare(&before.body, &after.body);
    html! {
        div.doc-compare {
            @if before.title != after.title {
                p { "Title: " del { (before.title) } " " ins { (after.title) } }
            }
            @if before.body == after.body {
                p.meta { "The text is the same as in revision " (before.number) "." }
            }
            @for piece in &pieces {
                @match piece {
                    Piece::Same(line) => { p { (line) } },
                    Piece::Skipped(1) => { p.meta { "1 line without changes" } },
                    Piece::Skipped(n) => { p.meta { (n) " lines without changes" } },
                    Piece::Words(words) => {
                        p {
                            @for (change, words) in words {
                                @match change {
                                    LineChange::Same => { (words) }
                                    LineChange::Removed => { del { (words) } " " }
                                    LineChange::Added => { ins { (words) } " " }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The changed lines with a little around them. A removed line and the added
/// one in its place are shown as one line when they share most of their words.
fn compare<'a>(before: &'a str, after: &'a str) -> Vec<Piece<'a>> {
    if before == after {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut same: Vec<&str> = Vec::new();
    let (mut removed, mut added) = (Vec::new(), Vec::new());
    for (change, line) in line_changes(before, after) {
        // An empty line only parts the paragraphs here.
        if line.trim().is_empty() {
            continue;
        }
        match change {
            LineChange::Same => {
                changed(&mut out, &mut removed, &mut added);
                same.push(line);
            }
            _ => {
                unchanged(&mut out, &mut same, false);
                let side = if change == LineChange::Removed {
                    &mut removed
                } else {
                    &mut added
                };
                side.push(line);
            }
        }
    }
    changed(&mut out, &mut removed, &mut added);
    unchanged(&mut out, &mut same, true);
    out
}

fn unchanged<'a>(out: &mut Vec<Piece<'a>>, same: &mut Vec<&'a str>, last: bool) {
    let lines = std::mem::take(same);
    let head = if out.is_empty() { 0 } else { AROUND };
    let tail = if last { 0 } else { AROUND };
    // Two short ends and a line that says little between them are no shorter.
    if lines.len() <= head + tail + 1 {
        out.extend(lines.into_iter().map(Piece::Same));
        return;
    }
    let skipped = lines.len() - head - tail;
    out.extend(lines[..head].iter().copied().map(Piece::Same));
    out.push(Piece::Skipped(skipped));
    out.extend(lines[head + skipped..].iter().copied().map(Piece::Same));
}

fn changed<'a>(out: &mut Vec<Piece<'a>>, removed: &mut Vec<&'a str>, added: &mut Vec<&'a str>) {
    let (removed, added) = (std::mem::take(removed), std::mem::take(added));
    let whole =
        |change: LineChange, line: &str| Piece::Words(vec![(change, line.trim().to_string())]);
    for n in 0..removed.len().max(added.len()) {
        match (removed.get(n), added.get(n)) {
            (Some(old), Some(new)) => match words(old, new) {
                Some(words) => out.push(Piece::Words(words)),
                None => {
                    out.push(whole(LineChange::Removed, old));
                    out.push(whole(LineChange::Added, new));
                }
            },
            (Some(old), None) => out.push(whole(LineChange::Removed, old)),
            (None, Some(new)) => out.push(whole(LineChange::Added, new)),
            (None, None) => {}
        }
    }
}

/// The words of a changed line, neighbours of one kind joined; `None` when the
/// two lines have less than half in common.
fn words(old: &str, new: &str) -> Option<Vec<(LineChange, String)>> {
    let mut out: Vec<(LineChange, String)> = Vec::new();
    let mut shared = 0;
    for (change, word) in word_changes(old, new) {
        if change == LineChange::Same {
            shared += word.len();
        }
        match out.last_mut() {
            Some((last, text)) if *last == change => text.push_str(word),
            _ => out.push((change, word.to_string())),
        }
    }
    (shared * 2 >= old.len().max(new.len())).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_with_a_few_new_words_is_shown_once() {
        assert_eq!(
            compare("the quick brown fox", "the slow brown fox"),
            [Piece::Words(vec![
                (LineChange::Same, "the ".to_string()),
                (LineChange::Removed, "quick ".to_string()),
                (LineChange::Added, "slow ".to_string()),
                (LineChange::Same, "brown fox".to_string()),
            ])]
        );
    }

    #[test]
    fn a_line_written_anew_is_shown_as_removed_and_added() {
        assert_eq!(
            compare("one two", "three four"),
            [
                Piece::Words(vec![(LineChange::Removed, "one two".to_string())]),
                Piece::Words(vec![(LineChange::Added, "three four".to_string())]),
            ]
        );
    }

    #[test]
    fn long_unchanged_stretches_are_counted() {
        let before = "a\nb\nc\nd\ne\nf\ng\nh\ni";
        let after = "a\nb\nc\nd\nE\nf\ng\nh\ni";
        assert_eq!(
            compare(before, after),
            [
                Piece::Skipped(2),
                Piece::Same("c"),
                Piece::Same("d"),
                Piece::Words(vec![(LineChange::Removed, "e".to_string())]),
                Piece::Words(vec![(LineChange::Added, "E".to_string())]),
                Piece::Same("f"),
                Piece::Same("g"),
                Piece::Skipped(2),
            ]
        );
        assert!(compare(before, before).is_empty());
    }
}
