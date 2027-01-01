//! A document opened over the page: its text with an editor in the text's
//! place, its history and its linked cards, beside the project's other
//! documents. The script fetches it from the document's address and swaps
//! `#doc` when the document changes; a browser that opens the address gets the
//! list of documents with the window over it.

use aurora_store::auth::Role;
use aurora_store::documents::{Document, RevisionSummary};
use maud::{Markup, html};

use super::super::data::DocumentData;
use super::super::document_history::ICON_RESTORE;
use super::super::time::when_tag;
use super::super::window::{self, Entry, Section};
use super::super::{listing, shell};
use super::{
    ICON_ARCHIVE, ICON_BOLD, ICON_CLOSE, ICON_CODE, ICON_HEADING, ICON_ITALIC, ICON_LINK,
    ICON_LIST, ICON_NUMBERED, ICON_PENCIL, ICON_PIN, ICON_PLUS, ICON_QUOTE, ICON_SEARCH,
    document_places, new_document_dialog, picker_at,
};
use crate::markdown;

const TEXT: &str = "text";
pub(in crate::pages) const HISTORY: &str = "history";

/// What the window opens with.
pub struct Opened {
    section: &'static str,
    /// One revision, in place of the list of them.
    revision: Option<Markup>,
}

impl Opened {
    pub fn text() -> Self {
        Self {
            section: TEXT,
            revision: None,
        }
    }

    pub fn history(revision: Option<Markup>) -> Self {
        Self {
            section: HISTORY,
            revision,
        }
    }
}

/// The address of a document.
fn address(data: &DocumentData) -> String {
    format!(
        "/p/{}/documents/{}",
        data.project.key, data.detail.document.id
    )
}

pub fn document_window(data: &DocumentData, opened: Opened) -> Markup {
    let doc = &data.detail.document;
    html! {
        div data-thing=(address(data)) data-project-key=(data.project.key) {
            dialog #doc-window.window.doc-window data-sections data-size="large" aria-label=(doc.title)
                data-address={ "doc-" (data.project.key) "-" (doc.id) } {
                (document_box(data, opened))
                (window::leave_dialog("doc-window-leave", "window-leave"))
            }
        }
    }
}

fn document_box(data: &DocumentData, opened: Opened) -> Markup {
    let doc = &data.detail.document;
    let shown = opened.section;
    let linked = data.detail.links.issues.len();
    html! {
        div.window-box #doc data-document-id=(doc.id) data-revision=(doc.revision)
            data-archived=(doc.archived) {
            nav.window-nav aria-label="Sections" {
                (window::about(tile(data), &doc.title, html! {
                    (data.project.name) " \u{b7} revision " (doc.revision)
                }))
                (window::group("Document", &[
                    Entry::new(TEXT, "Text", listing::ICON_DOC),
                    Entry::new(HISTORY, "History", listing::ICON_CLOCK).counting(data.revisions.len()),
                    Entry::new("linked", "Linked cards", ICON_LINK).counting(linked),
                ], shown))
                (all_documents(data))
                div.window-foot {
                    button.btn data-variant="ghost" data-size="sm" type="button" data-action="copy-window-link" {
                        (shell::icon(ICON_LINK)) "Copy link"
                    }
                    @if doc.archived {
                        button.btn data-variant="ghost" data-size="sm" type="button" data-action="unarchive-document" {
                            (shell::icon(listing::ICON_ROTATE)) "Restore"
                        }
                    } @else {
                        button.btn data-variant="ghost" data-size="sm" type="button" data-action="open-dialog"
                            data-dialog="doc-archive" {
                            (shell::icon(ICON_ARCHIVE)) "Archive"
                        }
                    }
                }
            }
            div.window-main {
                div.window-body tabindex="-1" {
                    (text(data, shown))
                    (history(data, shown, opened.revision))
                    (linked_cards(data, shown))
                }
                div.window-bar {
                    p.field-msg data-message-for="doc-editor" role="alert" {}
                    span.meta { "Not saved yet" }
                    button.btn type="button" data-variant="outline" data-action="cancel-edit" { "Discard" }
                    button.btn type="submit" form="doc-editor" data-variant="primary" { "Save" }
                }
            }
            (window::close_button())
            @if !doc.archived {
                (link_dialog(data))
                (archive_dialog(doc, data.detail.children.len()))
            }
            (new_document_dialog("doc-new", &data.documents))
        }
    }
}

fn tile(data: &DocumentData) -> Markup {
    let doc = &data.detail.document;
    if doc.parent.is_none() {
        listing::tile(listing::hue(doc.id), listing::ICON_DOCS)
    } else {
        listing::tile(6, listing::ICON_DOC)
    }
}

/// The tree of the project's documents, the shown one marked.
fn all_documents(data: &DocumentData) -> Markup {
    let key = data.project.key.as_str();
    html! {
        div.window-group {
            p { "All documents" }
            @for (depth, doc) in &data.documents {
                a href={ "/p/" (key) "/documents/" (doc.id) } data-depth=(depth.min(&4)) title=(doc.title)
                    aria-current=[(doc.id == data.detail.document.id).then_some("page")] {
                    (listing::tile(
                        if *depth == 0 { listing::hue(doc.id) } else { 6 },
                        if *depth == 0 { listing::ICON_DOCS } else { listing::ICON_DOC },
                    ))
                    span { (doc.title) }
                }
            }
            button type="button" data-action="open-dialog" data-dialog="doc-new" {
                (shell::icon(ICON_PLUS))
                span { "New document" }
            }
        }
    }
}

fn section(
    name: &str,
    title: &str,
    about: Markup,
    tools: Markup,
    shown: &str,
    body: Markup,
) -> Markup {
    let section = Section {
        name,
        title,
        about,
        tools,
        list: "Document",
    };
    window::section(&section, shown, body)
}

fn text(data: &DocumentData, shown: &str) -> Markup {
    let doc = &data.detail.document;
    let empty = doc.body.trim().is_empty();
    let edited_by = data.revisions.first().and_then(|r| r.author.as_deref());
    let words = doc.body.split_whitespace().count();
    let about = html! {
        "Edited " (when_tag(doc.updated))
        @if let Some(name) = edited_by { " by " (name) }
        @if !empty { " \u{b7} " (listing::count(words, "word", "words")) }
    };
    let tools = html! {
        @if !doc.archived {
            button.btn.doc-edit-button data-variant="ghost" data-size="icon-sm" type="button"
                data-action="edit-document" title="Edit" {
                (shell::icon(ICON_PENCIL))
                span.sr-only { "Edit" }
            }
        }
    };
    section(
        TEXT,
        &doc.title,
        about,
        tools,
        shown,
        html! {
            p.field-msg #page-msg role="alert" {}
            @if doc.archived {
                div.alert.doc-archived role="note" {
                    (shell::icon(ICON_ARCHIVE))
                    h2 { "This document is archived" }
                    section {
                        p { "It is hidden from the list and from the agents. Restore it to edit it again." }
                        button.btn data-variant="outline" data-size="sm" type="button" data-action="unarchive-document" {
                            "Restore"
                        }
                    }
                }
            }
            div.doc-layout {
                div.doc-main {
                    @if empty {
                        div.empty.doc-empty #doc-body {
                            header {
                                figure { (shell::icon(listing::ICON_DOC)) }
                                h2 { "Nothing written yet" }
                                p { "Notes, plans and specs, in Markdown. The agent on a linked card gets it." }
                            }
                            @if !doc.archived {
                                section {
                                    button.btn data-variant="primary" type="button" data-action="edit-document" {
                                        (shell::icon(ICON_PENCIL)) "Start writing"
                                    }
                                }
                            }
                        }
                    } @else {
                        article.markdown.prose #doc-body aria-label="Document" {
                            (markdown::render(&doc.body))
                        }
                    }
                    @if !doc.archived { (editor(doc)) }
                }
                (side(data))
            }
        },
    )
}

fn side(data: &DocumentData) -> Markup {
    let key = data.project.key.as_str();
    let detail = &data.detail;
    let doc = &detail.document;
    let owner = data.user.role == Role::Owner;
    let pinned = data.pinned == Some(doc.id);
    let created_by = data.revisions.last().and_then(|r| r.author.as_deref());
    let places = document_places(&data.documents, Some(doc.id));
    let parent = doc.parent.map(|p| p.to_string()).unwrap_or_default();
    html! {
        aside.card.doc-side aria-label="About this document" {
            section {
                dl.doc-facts {
                    dt #doc-parent-label { "Inside" }
                    dd {
                        @if doc.archived {
                            @if let Some(up) = detail.ancestors.last() {
                                a href={ "/p/" (key) "/documents/" (up.id) } { (up.title) }
                            } @else { "Top level" }
                        } @else {
                            (picker_at("doc-parent", "parent", &places, &parent))
                        }
                    }
                    dt { "Created" }
                    dd {
                        (when_tag(doc.created))
                        @if let Some(name) = created_by { " by " (name) }
                    }
                    dt { "Revisions" }
                    dd { (doc.revision) }
                }
                @if owner && !doc.archived {
                    label.label.switch-line.doc-pin {
                        span {
                            "Pinned for the agents"
                            span.hint { "Coordinators start with it" }
                        }
                        input.input #doc-pin type="checkbox" role="switch" checked[pinned];
                    }
                } @else if pinned {
                    p.hint { (shell::icon(ICON_PIN)) " Pinned for the agents" }
                }
            }
        }
    }
}

fn history(data: &DocumentData, shown: &str, revision: Option<Markup>) -> Markup {
    let base = format!("{}/history", address(data));
    let one = revision.is_some();
    let count = listing::count(data.revisions.len(), "revision", "revisions");
    html! {
        section.window-section data-section=(HISTORY) aria-label="History" data-loaded[one]
            hidden[shown != HISTORY] {
            (window::to_list("Document"))
            div.window-section data-list hidden[one] {
                (super::super::project_settings_view::head_text("History", html! {
                    (count) ". Open one to compare it with the one before."
                }, html! {}))
                p.field-msg data-message role="alert" {}
                ul.window-rows.rows-revisions {
                    @for line in &data.revisions { (revision_row(data, &base, line)) }
                }
            }
            (revision.unwrap_or_else(|| html! { div data-part hidden {} }))
        }
    }
}

fn revision_row(data: &DocumentData, base: &str, line: &RevisionSummary) -> Markup {
    let doc = &data.detail.document;
    html! {
        li {
            div {
                a href={ (base) "/" (line.number) } { "Revision " (line.number) }
                p.meta {
                    (line.author.as_deref().unwrap_or("unknown")) " \u{b7} " (when_tag(line.created))
                    " \u{b7} " (line.chars) " characters"
                    @if let Some(note) = &line.note { " \u{b7} " (note) }
                }
            }
            @if line.number == doc.revision {
                span.badge data-variant="secondary" { "Current" }
            } @else if !doc.archived {
                button.btn data-variant="outline" data-size="sm" type="button" data-action="restore-revision"
                    data-revision=(line.number) data-base-revision=(doc.revision) {
                    (shell::icon(ICON_RESTORE)) "Bring back"
                }
            }
        }
    }
}

fn linked_cards(data: &DocumentData, shown: &str) -> Markup {
    let key = data.project.key.as_str();
    let doc = &data.detail.document;
    let issues = &data.detail.links.issues;
    let tools = html! {
        @if !doc.archived {
            button.btn data-variant="outline" data-size="sm" type="button" data-action="open-dialog"
                data-dialog="doc-link" {
                (shell::icon(ICON_LINK)) "Link a card"
            }
        }
    };
    let about = html! { "The agent on a linked card gets this document." };
    section(
        "linked",
        "Linked cards",
        about,
        tools,
        shown,
        html! {
            p.field-msg data-message role="alert" {}
            @if issues.is_empty() {
                p.meta { "No card is linked yet." }
            } @else {
                ul.window-rows.rows-linked {
                    @for issue in issues {
                        li {
                            span.ident { (issue.identifier) }
                            div { a href={ "/p/" (key) "/" (issue.number) } { (issue.title) } }
                            @if !doc.archived {
                                button.btn data-variant="ghost" data-size="icon-sm" type="button"
                                    data-action="remove-doc-link" data-link-id=(issue.link_id)
                                    title={ "Unlink " (issue.identifier) } {
                                    (shell::icon(ICON_CLOSE))
                                    span.sr-only { "Unlink " (issue.identifier) }
                                }
                            }
                        }
                    }
                }
            }
        },
    )
}

/// The project's issues, already linked ones shown but not choosable.
fn link_dialog(data: &DocumentData) -> Markup {
    let links = &data.detail.links;
    listing::dialog(
        "doc-link",
        false,
        html! {
            form data-form="add-doc-link" {
                (listing::dialog_parts("doc-link", "Link this document",
                    "The agent working on a linked card gets this document.", html! {
                    section {
                        label.input-group {
                            (shell::icon(ICON_SEARCH))
                            input.input #doc-link-filter type="search" autocomplete="off" data-pick-filter
                                placeholder="Filter by number or title" aria-label="Filter cards";
                        }
                        div.pick-list role="radiogroup" aria-label="Cards" {
                            @for issue in &data.issues {
                                @let linked = links.issues.iter().any(|l| l.number == issue.number);
                                label data-filter=(format!("{} {}", issue.identifier, issue.title).to_lowercase()) {
                                    input type="radio" name="target" value={ "issue:" (issue.number) } disabled[linked];
                                    span.ident { (issue.identifier) }
                                    span.name { (issue.title) }
                                    @if linked { span.linked { "linked" } }
                                }
                            }
                        }
                        p.hint { "Not in the list? Type the card's number and press Link." }
                        p.field-msg role="alert" {}
                    }
                    footer {
                        (listing::cancel())
                        button.btn data-variant="primary" type="submit" { "Link" }
                    }
                }))
            }
        },
    )
}

/// A document with pages inside cannot be archived; the window says so instead.
fn archive_dialog(doc: &Document, children: usize) -> Markup {
    let about = if children == 0 {
        "It leaves the list and is no longer pinned for the agents. You can restore it later."
            .to_string()
    } else {
        format!(
            "It has {} inside. Move or archive them first.",
            listing::count(children, "page", "pages")
        )
    };
    html! {
        dialog.dialog.confirm-dialog #doc-archive aria-labelledby="doc-archive-title" aria-describedby="doc-archive-about" {
            div {
                (listing::dialog_parts("doc-archive", &format!("Archive \u{201c}{}\u{201d}?", doc.title), &about, html! {
                    p.field-msg role="alert" {}
                    footer {
                        (listing::cancel())
                        button.btn data-variant="destructive" type="button" data-action="archive-document"
                            disabled[children > 0] { "Archive" }
                    }
                }))
            }
        }
    }
}

/// The editor in place of the text: title, Write and Preview tabs, a toolbar
/// that puts Markdown around the selection. The window's bar saves it.
fn editor(doc: &Document) -> Markup {
    let tools: [(&str, &str, &str); 8] = [
        ("heading", "Heading", ICON_HEADING),
        ("bold", "Bold (Ctrl B)", ICON_BOLD),
        ("italic", "Italic (Ctrl I)", ICON_ITALIC),
        ("bullets", "Bulleted list", ICON_LIST),
        ("numbers", "Numbered list", ICON_NUMBERED),
        ("quote", "Quote", ICON_QUOTE),
        ("code", "Code", ICON_CODE),
        ("link", "Link", ICON_LINK),
    ];
    html! {
        form #doc-editor data-form="save-document" data-keep hidden {
            div.alert #doc-conflict data-variant="destructive" role="alert" hidden {
                (shell::icon(listing::ICON_WARN))
                h2 { "Someone saved a newer revision while you were editing" }
                section {
                    p { "Your text is still here and nothing was saved. Copy what you need, then load the latest revision." }
                    button.btn data-variant="outline" data-size="sm" type="button" data-action="reload-document" {
                        (shell::icon(listing::ICON_ROTATE)) "Load the latest revision"
                    }
                }
            }
            div.card.doc-editor {
                input.input.title-input #doc-edit-title name="title" value=(doc.title) required maxlength="200"
                    aria-label="Title" autocomplete="off";
                div.editor-bar {
                    div.tabs #doc-write-tabs {
                        nav role="tablist" aria-label="Document editor" aria-orientation="horizontal" data-variant="line" {
                            button type="button" role="tab" #doc-tab-write aria-controls="doc-write-panel"
                                aria-selected="true" tabindex="0" { "Write" }
                            button type="button" role="tab" #doc-tab-preview aria-controls="doc-preview-panel"
                                aria-selected="false" tabindex="-1" { "Preview" }
                        }
                    }
                    div.format role="toolbar" aria-label="Formatting" aria-controls="doc-edit-body" {
                        @for (n, (mark, label, icon)) in tools.iter().enumerate() {
                            @if n == 3 || n == 6 { span.sep aria-hidden="true" {} }
                            button.btn data-variant="ghost" data-size="icon-sm" type="button" data-md=(mark)
                                title=(label) aria-label=(label) {
                                (shell::icon(icon))
                            }
                        }
                    }
                }
                div role="tabpanel" #doc-write-panel aria-labelledby="doc-tab-write" {
                    textarea.textarea #doc-edit-body name="body" maxlength="200000" aria-label="Text, in Markdown" {
                        "\n" (doc.body)
                    }
                }
                div role="tabpanel" #doc-preview-panel aria-labelledby="doc-tab-preview" hidden {
                    div.markdown.prose #doc-preview aria-label="Preview" {}
                }
            }
        }
    }
}
