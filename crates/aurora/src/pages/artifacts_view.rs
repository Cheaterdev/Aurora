//! A task's Artifacts tab: the list, the history of the chosen artifact and
//! a viewer for the revision shown. Images and downloads load from the file
//! route of the artifacts API, never from the page; text is read from the
//! same stored file on the server and goes through maud's escaping (markdown
//! through the safe renderer). No script and no inline style.

use aurora_store::artifacts::{Artifact, Revision};
use maud::{Markup, html};

use super::changes_view::issue_tabs;
use super::data::{ArtifactsData, TEXT_VIEW_BYTES};
use super::time::when_tag;
use super::view::{Frame, layout};

const RASTER: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/avif",
    "image/bmp",
];

fn content_url(key: &str, artifact: i64, revision: i64) -> String {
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
        section aria-labelledby="artifact-list" {
            h2 #artifact-list { "Artifacts" }
            ul.artifact-list {
                @for artifact in &data.artifacts {
                    li.artifact-item aria-current=[(Some(artifact.id) == chosen).then_some("true")] {
                        a.artifact-name href={ (page_url(key, data.issue.number, artifact.id, None, false)) "#artifact-view" }
                            aria-current=[(Some(artifact.id) == chosen).then_some("page")] {
                            (artifact.name)
                        }
                        span.badge data-variant="secondary" { (artifact.kind) }
                        @if let Some(latest) = &artifact.latest {
                            span.meta {
                                "revision " (latest.number) " of " (artifact.revision_count)
                                ", " (size_text(latest.size)) ", "
                                (provenance(data, latest)) ", " (when_tag(latest.created))
                            }
                        }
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
                        span.meta {
                            (size_text(revision.size)) ", " (provenance(data, revision))
                            ", " (when_tag(revision.created)) ", " (revision.media_type)
                        }
                        @if revision.sha256.is_some() {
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
        @if revision.sha256.is_some() {
            p {
                a.btn href=(content_url(key, artifact.id, revision.number)) data-variant="default" download
                    aria-label={ "Download " (artifact.name) } { "Download" }
            }
        }
    }
}

fn viewer(data: &ArtifactsData, artifact: &Artifact, revision: &Revision) -> Markup {
    let key = data.project.key.as_str();
    let number = data.issue.number;
    let stored = revision.sha256.is_some();
    html! {
        section #artifact-view aria-labelledby="artifact-view-title" {
            h2 #artifact-view-title { (artifact.name) ", revision " (revision.number) }
            @if stored && RASTER.contains(&revision.media_type.as_str()) {
                div.artifact-tools role="group" aria-label="Image size" {
                    a.btn href={ (page_url(key, number, artifact.id, Some(revision.number), false)) "#artifact-view" }
                        data-variant="outline" data-size="sm" aria-pressed=(!data.actual_size) { "Fit" }
                    a.btn href={ (page_url(key, number, artifact.id, Some(revision.number), true)) "#artifact-view" }
                        data-variant="outline" data-size="sm" aria-pressed=(data.actual_size) { "Actual size" }
                }
                div.artifact-image data-size=(if data.actual_size { "actual" } else { "fit" }) tabindex="0"
                    role="group" aria-label={ "Image " (artifact.name) } {
                    img src=(content_url(key, artifact.id, revision.number)) alt=(artifact.name);
                }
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
                @if data.artifacts.is_empty() {
                    p.empty { "No artifacts yet. Files a run or a person attaches to this task show here." }
                } @else {
                    (list_part(data))
                    @if let Some((artifact, revision)) = shown {
                        (viewer(data, artifact, revision))
                        (history_part(data, artifact))
                    }
                }
            }
        },
    )
}
