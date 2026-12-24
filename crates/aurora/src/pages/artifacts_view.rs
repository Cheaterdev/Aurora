//! A task's Artifacts tab: the list, the history of the chosen artifact and
//! a viewer for the revision shown. Images and downloads load from the file
//! route of the artifacts API, never from the page; text is read from the
//! same stored file on the server and goes through maud's escaping (markdown
//! through the safe renderer). Pictures may offer the viewers of
//! `artifact_images`. No inline script or style.

use aurora_store::artifact_review::{ApprovalState, MAX_REASON_CHARS, Verdict};
use aurora_store::artifacts::{Artifact, Revision};
use aurora_store::reviews::ActorKind;
use maud::{Markup, html};

use super::artifact_images::{self, Comparison, ImageView};
use super::changes_view::issue_tabs;
use super::contexts::fresh_request_id;
use super::data::{ArtifactsData, TEXT_VIEW_BYTES};
use super::project_settings_view::{ICON_BACK, head_text, row_arrow};
use super::time::when_tag;
use super::view::{Frame, layout};
use super::{listing, shell};

const REMOVED: &str = "File removed by retention";

pub(super) const RASTER: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/avif",
    "image/bmp",
];

pub(super) fn content_url(key: &str, artifact: i64, revision: i64) -> String {
    format!("/api/v1/projects/{key}/artifacts/{artifact}/revisions/{revision}/content")
}

fn page_url(key: &str, number: i64, artifact: i64, revision: Option<i64>, actual: bool) -> String {
    let mut url = format!("/p/{key}/{number}/artifacts?artifact={artifact}");
    if let Some(revision) = revision {
        url.push_str(&format!("&revision={revision}"));
    }
    if actual {
        url.push_str("&size=actual");
    }
    url
}

fn size_text(bytes: i64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes.max(0) as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn who(data: &ArtifactsData, id: Option<i64>) -> String {
    id.and_then(|id| data.users.iter().find(|u| u.id == id))
        .map_or_else(|| "unknown".to_string(), |u| u.name.clone())
}

fn provenance(data: &ArtifactsData, revision: &Revision) -> Markup {
    let key = data.project.key.as_str();
    html! {
        "by " (who(data, revision.created_by))
        @if let Some(run) = revision.run_id {
            ", " a href={ "/p/" (key) "/runs/" (run) } { "run " (run) }
        }
        @if let Some(source) = &revision.source_revision {
            ", source " code { (source.get(..10).unwrap_or(source)) }
        }
    }
}

fn list_part(data: &ArtifactsData) -> Markup {
    let key = data.project.key.as_str();
    let chosen = data.selected.as_ref().map(|a| a.id);
    html! {
        section.window-section.artifact-index aria-label="Artifacts" {
            (head_text("Artifacts", html! { "Files the agents and people made for this card." }, html! {}))
            ul.window-rows.rows-artifacts {
                @for artifact in &data.artifacts {
                    @let picture = artifact.latest.as_ref().is_some_and(artifact_images::is_picture);
                    li aria-current=[(Some(artifact.id) == chosen).then_some("true")] {
                        (listing::tile(if picture { 4 } else { 0 }, if picture { listing::ICON_EYE } else { listing::ICON_DOC }))
                        div {
                            span.row-name {
                                a.row-link href={ (page_url(key, data.issue.number, artifact.id, None, false)) "#artifact-view" }
                                    aria-current=[(Some(artifact.id) == chosen).then_some("page")] {
                                    (artifact.name)
                                }
                            }
                            span.meta.row-line {
                                (artifact.kind)
                                @if let Some(latest) = &artifact.latest {
                                    " \u{b7} " (size_text(latest.size))
                                    " \u{b7} revision " (latest.number) " of " (artifact.revision_count)
                                    " \u{b7} by " (who(data, latest.created_by)) ", " (when_tag(latest.created))
                                }
                            }
                        }
                        span.wide-only {
                            @if let Some(latest) = &artifact.latest { (state_badge(latest.review_state)) }
                        }
                        (row_arrow())
                    }
                }
            }
        }
    }
}

fn history_part(data: &ArtifactsData, artifact: &Artifact) -> Markup {
    let key = data.project.key.as_str();
    html! {
        section aria-labelledby="artifact-history" {
            h2 #artifact-history { "History of " (artifact.name) }
            ol.artifact-history {
                @for revision in artifact.revisions.iter().rev() {
                    li.artifact-revision aria-current=[(revision.number == data.shown).then_some("true")] {
                        a href={ (page_url(key, data.issue.number, artifact.id, Some(revision.number), false)) "#artifact-view" } {
                            "Revision " (revision.number)
                        }
                        (state_badge(revision.review_state))
                        span.meta {
                            (size_text(revision.size)) ", " (provenance(data, revision))
                            ", " (when_tag(revision.created)) ", " (revision.media_type)
                        }
                        @if revision.file_removed.is_some() {
                            span.meta { (REMOVED) }
                        } @else if revision.has_file() {
                            a.btn href=(content_url(key, artifact.id, revision.number))
                                data-variant="outline" data-size="sm" download
                                aria-label={ "Download revision " (revision.number) " of " (artifact.name) } {
                                "Download"
                            }
                        }
                    }
                }
            }
        }
    }
}

fn facts(data: &ArtifactsData, artifact: &Artifact, revision: &Revision) -> Markup {
    let key = data.project.key.as_str();
    html! {
        dl.artifact-facts {
            dt { "Name" } dd { (artifact.name) }
            dt { "Kind" } dd { (artifact.kind) }
            dt { "Revision" } dd { (revision.number) }
            dt { "Size" } dd { (size_text(revision.size)) " (" (revision.size) " bytes)" }
            dt { "Media type" } dd { (revision.media_type) }
            @if let Some(hash) = &revision.sha256 {
                dt { "SHA-256" } dd { code.artifact-hash { (hash) } }
            }
            @if let Some(reference) = &revision.reference {
                dt { "Reference" } dd { (reference) }
            }
            dt { "Made" } dd { (provenance(data, revision)) ", " (when_tag(revision.created)) }
        }
        @if revision.file_removed.is_some() {
            p.meta { (REMOVED) }
        } @else if revision.has_file() {
            p {
                a.btn href=(content_url(key, artifact.id, revision.number)) data-variant="default" download
                    aria-label={ "Download " (artifact.name) } { "Download" }
            }
        }
    }
}

/// The picture, or one of the other viewers when it was asked for and fits;
/// the links offer only the viewers that fit.
fn picture(data: &ArtifactsData, artifact: &Artifact, revision: &Revision) -> Markup {
    let key = data.project.key.as_str();
    let number = data.issue.number;
    let numbers = artifact_images::comparable(artifact, revision);
    let view = match data.view {
        ImageView::Compare if !numbers.is_empty() => ImageView::Compare,
        ImageView::Icons if data.square => ImageView::Icons,
        _ => ImageView::Plain,
    };
    let here = page_url(key, number, artifact.id, Some(revision.number), false);
    html! {
        @if !numbers.is_empty() || data.square {
            nav.artifact-tools aria-label="Image viewer" {
                a.btn href={ (here) "#artifact-view" } data-variant="outline" data-size="sm"
                    aria-current=[(view == ImageView::Plain).then_some("page")] { "Image" }
                @if !numbers.is_empty() {
                    a.btn href={ (here) "&view=compare#artifact-view" } data-variant="outline" data-size="sm"
                        aria-current=[(view == ImageView::Compare).then_some("page")] { "Compare revisions" }
                }
                @if data.square {
                    a.btn href={ (here) "&view=icons#artifact-view" } data-variant="outline" data-size="sm"
                        aria-current=[(view == ImageView::Icons).then_some("page")] { "Icon sizes" }
                }
            }
        }
        @match view {
            ImageView::Compare => {
                (artifact_images::compare(&Comparison {
                    key,
                    number,
                    artifact,
                    shown: revision.number,
                    numbers: &numbers,
                    from: data.compare.0,
                    to: data.compare.1,
                }))
            }
            ImageView::Icons => { (artifact_images::icons(key, artifact, revision)) }
            ImageView::Plain => {
                div.artifact-tools role="group" aria-label="Image size" {
                    a.btn href={ (here) "#artifact-view" }
                        data-variant="outline" data-size="sm" aria-pressed=(!data.actual_size) { "Fit" }
                    a.btn href={ (page_url(key, number, artifact.id, Some(revision.number), true)) "#artifact-view" }
                        data-variant="outline" data-size="sm" aria-pressed=(data.actual_size) { "Actual size" }
                }
                div.artifact-image data-size=(if data.actual_size { "actual" } else { "fit" }) tabindex="0"
                    role="group" aria-label={ "Image " (artifact.name) } {
                    img src=(content_url(key, artifact.id, revision.number)) alt=(artifact.name);
                }
            }
        }
    }
}

fn viewer(data: &ArtifactsData, artifact: &Artifact, revision: &Revision) -> Markup {
    let stored = revision.has_file();
    html! {
        section #artifact-view aria-labelledby="artifact-view-title" {
            h2 #artifact-view-title { (artifact.name) ", revision " (revision.number) }
            @if artifact_images::is_picture(revision) {
                (picture(data, artifact, revision))
                (facts(data, artifact, revision))
            } @else if let (true, Some(text)) = (stored, &data.text) {
                @match text {
                    Ok((body, cut)) => {
                        @if revision.media_type == "text/markdown" {
                            div.artifact-text.markdown tabindex="0" role="region" aria-label={ "Text of " (artifact.name) } {
                                (crate::markdown::render(body))
                            }
                        } @else {
                            pre.artifact-text tabindex="0" role="region" aria-label={ "Text of " (artifact.name) } { (body) }
                        }
                        @if *cut {
                            p.meta { "Showing the first " (size_text(TEXT_VIEW_BYTES as i64)) "; download the file for the rest." }
                        }
                    }
                    Err(reason) => { p.field-msg role="alert" { (reason) } }
                }
                (facts(data, artifact, revision))
            } @else {
                (facts(data, artifact, revision))
            }
        }
    }
}

fn state_badge(state: ApprovalState) -> Markup {
    let (variant, text) = match state {
        ApprovalState::Pending => ("secondary", "Waiting for review"),
        ApprovalState::Approved => ("default", "Approved"),
        ApprovalState::Rejected => ("destructive", "Rejected"),
    };
    html! { span.badge data-variant=(variant) { (text) } }
}

fn review_part(data: &ArtifactsData, artifact: &Artifact, revision: &Revision) -> Markup {
    let key = data.project.key.as_str();
    let number = data.issue.number;
    let newest = artifact
        .latest
        .as_ref()
        .is_some_and(|l| l.number == revision.number);
    html! {
        section #artifact-review aria-labelledby="artifact-review-title" {
            h2 #artifact-review-title { "Review of revision " (revision.number) }
            @if let Some(notice) = &data.notice {
                p.field-msg role="alert" { (notice) }
            }
            p { (state_badge(revision.review_state)) }
            @if data.decisions.is_empty() {
                p.meta { "No decisions yet." }
            } @else {
                ul.artifact-decisions {
                    @for d in &data.decisions {
                        li {
                            strong { (d.actor_name) }
                            @if d.actor_kind == ActorKind::Agent { " (agent)" }
                            " " (if d.decision == Verdict::Approve { "approved" } else { "rejected" })
                            ", " (when_tag(d.created))
                            @if !d.counted { " - recorded, does not count" }
                            @if let Some(reason) = &d.reason {
                                p.review-note { (reason) }
                            }
                        }
                    }
                }
                @if !data.agent_counts && data.decisions.iter().any(|d| !d.counted) {
                    p.hint { "An agent's decision is recorded but does not decide; a person has to." }
                }
            }
            @if data.may_write && newest {
                form.review-decide method="post" action={ "/p/" (key) "/" (number) "/artifacts/decide" } {
                    input type="hidden" name="request_id" value=(fresh_request_id());
                    input type="hidden" name="artifact" value=(artifact.id);
                    input type="hidden" name="revision" value=(revision.number);
                    div.field {
                        label for="artifact-reason" { "Reason (optional)" }
                        textarea.textarea #artifact-reason name="reason" rows="2"
                            maxlength=(MAX_REASON_CHARS) {}
                    }
                    div.review-actions {
                        button.btn type="submit" name="decision" value="approve" { "Approve" }
                        button.btn data-variant="destructive" type="submit" name="decision" value="reject" {
                            "Reject"
                        }
                    }
                }
            } @else if !newest {
                p.hint { "Only the newest revision takes a decision." }
            }
            h3 #artifact-comments { "Comments" }
            @if data.comments.is_empty() {
                p.meta { "No comments on this revision." }
            } @else {
                ul.artifact-comments {
                    @for c in &data.comments {
                        li {
                            strong { (c.author.name) } ", " (when_tag(c.created))
                            div.markdown { (crate::markdown::render(&c.body)) }
                        }
                    }
                }
            }
            @if data.may_write {
                form.comment-form method="post" action={ "/p/" (key) "/" (number) "/artifacts/comments" } {
                    input type="hidden" name="request_id" value=(fresh_request_id());
                    input type="hidden" name="artifact" value=(artifact.id);
                    input type="hidden" name="revision" value=(revision.number);
                    div.field {
                        label for="artifact-comment" { "Add a comment" }
                        textarea.textarea #artifact-comment name="body" rows="3" required {}
                    }
                    button.btn type="submit" { "Comment" }
                }
            }
        }
    }
}

pub fn artifacts_page(data: &ArtifactsData) -> Markup {
    let key = data.project.key.as_str();
    let issue = &data.issue;
    let title = format!("{} Artifacts", issue.identifier);
    let mut frame = Frame::new(&title, "artifacts");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    let shown = data.selected.as_ref().and_then(|a| {
        a.revisions
            .iter()
            .find(|r| r.number == data.shown)
            .map(|r| (a, r))
    });
    layout(
        &frame,
        html! {
            article.issue.artifacts-page {
                nav.breadcrumb.crumbs aria-label="Breadcrumb" {
                    ol {
                        li { a href={ "/p/" (key) } { (data.project.name) } }
                        li aria-hidden="true" { "\u{a0}/\u{a0}" }
                        li { a href={ "/p/" (key) "/" (issue.number) } { (issue.identifier) } }
                        li aria-hidden="true" { "\u{a0}/\u{a0}" }
                        li { span aria-current="page" { "Artifacts" } }
                    }
                }
                div.issue-head {
                    h1 { span.ident { (issue.identifier) } " " (issue.title) }
                }
                (issue_tabs(key, issue.number, "artifacts", data.artifacts.len() as i64))
                // The card's window on the board takes this out of the page. It
                // shows either the list or the one picked in it (`data-one`).
                div.window-section.artifacts-part data-part data-one[data.picked] {
                    @if data.artifacts.is_empty() {
                        (head_text("Artifacts", html! {
                            "No artifacts yet. Files a run or a person attaches to this task show here."
                        }, html! {}))
                    } @else {
                        (list_part(data))
                        @if let Some((artifact, revision)) = shown {
                            div.window-section.artifact-one {
                                a.window-back href={ "/p/" (key) "/" (issue.number) "/artifacts" } {
                                    (shell::icon(ICON_BACK)) "Artifacts"
                                }
                                (viewer(data, artifact, revision))
                                (review_part(data, artifact, revision))
                                (history_part(data, artifact))
                            }
                        }
                    }
                }
            }
        },
    )
}
