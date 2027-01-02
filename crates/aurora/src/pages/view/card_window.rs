//! A card opened over whatever page the person is on: the window's frame, which
//! is part of every page, and what the script fetches into it. A browser that
//! opens the address of a card, of a part of it or of a run gets the board with
//! the filled window over it.

use aurora_store::agents::Agent;
use aurora_store::comments::Comment;
use aurora_store::runs::{Run, RunStatus};
use maud::{Markup, html};

use super::super::chats_view::{self, CardChats};
use super::super::data::{IssueData, RunPageData};
use super::super::plans_view::{self, CardPlan};
use super::super::project_settings_view::{ICON_BACK, head_text};
use super::super::team_picker::Teams;
use super::super::time::when_tag;
use super::super::window::{self, Entry};
use super::super::{blocks, listing, question, shell};
use super::{
    ICON_ARCHIVE, ICON_LINK, ICON_PENCIL, Lookup, activity_list, author_mark, body_pieces,
    card_editor, card_words, comment_count, comments_list, elapsed, fields, folded,
    original_section, output_panel, people_notice, relations, run_fragment, run_mark, runs_list,
    started_by, state_icon, triage_chip, upcoming_starts, workflow_confirmations, workflow_limits,
};

const TASK: &str = "task";

const ICON_COMMENTS: &str = "M4 5h16v11H10l-5 4v-4H4z";

/// What a window drawn by the server opens with.
pub struct Opened {
    pub section: &'static str,
    /// What the section holds, when it is one the script fetches.
    pub part: Option<Markup>,
}

impl Opened {
    pub fn task() -> Self {
        Self {
            section: TASK,
            part: None,
        }
    }
}

/// The empty window, in every page.
pub(super) fn frame() -> Markup {
    dialog(blank(), false)
}

fn blank() -> Markup {
    html! {
        div.window-box {
            nav.window-nav aria-label="Sections" {}
            div.window-main {
                div.window-body tabindex="-1" { p.meta { "Loading\u{2026}" } }
            }
            (window::close_button())
        }
    }
}

/// The window an address names. It is open before the script makes it modal.
pub fn served_card(inner: Markup) -> Markup {
    dialog(inner, true)
}

fn dialog(inner: Markup, served: bool) -> Markup {
    html! {
        dialog #card-panel.window data-sections data-size="large" aria-label="Card"
            data-served[served] open[served] {
            (inner)
            (window::leave_dialog("card-panel-leave", "card-leave"))
        }
        template #card-panel-blank { (blank()) }
    }
}

/// What is in the frame.
pub fn issue_window(
    data: &IssueData,
    agents: &[Agent],
    chats: Option<&CardChats>,
    plan: Option<&CardPlan>,
    opened: Opened,
) -> Markup {
    let Opened {
        section: shown,
        part: mut held,
    } = opened;
    let mut fetched = |name: &str, title: &str, address: &str| {
        let list = &data.detail.issue.identifier;
        match if name == shown { held.take() } else { None } {
            Some(held) => window::loaded(name, title, list, address, held),
            None => window::fetched(name, title, list, address, shown),
        }
    };
    let issue = &data.detail.issue;
    let links = &data.detail.links;
    let base = format!("/p/{}/{}", data.project.key, issue.number);
    let related = usize::from(issue.parent.is_some())
        + data.detail.children.len()
        + links.blocks.len()
        + links.blocked_by.len()
        + links.related.len()
        + links.duplicates.len()
        + links.duplicated_by.len()
        + data.detail.documents.len();
    let artifacts = usize::try_from(data.artifact_count).unwrap_or(0);
    let state = data.columns.iter().find(|c| c.id == issue.column_id);
    let mark = html! {
        span.card-state {
            @if let Some(column) = state { (state_icon(column.state_type)) }
        }
    };
    let lookup = Lookup::new(
        &data.columns,
        &data.types,
        &data.labels,
        &data.users,
        &data.initiatives,
        &data.cycles,
    );
    let changes = fetched("changes", "Changes", &format!("{base}/changes"));
    let artifact_part = fetched("artifacts", "Artifacts", &format!("{base}/artifacts"));
    let run = if shown == "runs" { held } else { None };
    html! {
        div.window-box data-project-key=(data.project.key) data-issue-id=(issue.id) data-issue-number=(issue.number)
            data-title=(issue.identifier) {
            nav.window-nav aria-label="Sections" {
                (window::about(mark, &issue.identifier, html! { (data.project.name) }))
                (window::group("Card", &[
                    Some(Entry::new(TASK, "Details", listing::ICON_DOC)),
                    plan.map(|plan| {
                        Entry::new("tree", "Tasks", listing::ICON_TREE).counting(plan.tasks.len())
                    }),
                    Some(Entry::new("comments", "Comments", ICON_COMMENTS).counting(comment_count(&data.comments))),
                    Some(Entry::new("activity", "Activity", listing::ICON_LOG)),
                ].into_iter().flatten().collect::<Vec<_>>(), shown))
                (window::group("Work", &[
                    Entry::new("changes", "Changes", listing::ICON_BRANCH).counting(data.revisions),
                    Entry::new("artifacts", "Artifacts", ICON_ARCHIVE).counting(artifacts),
                    Entry::new("runs", "Runs", listing::ICON_PLAY).counting(data.runs.len()),
                ], shown))
                (window::group("Around it", &[
                    Entry::new("links", "Links", ICON_LINK).counting(related),
                ], shown))
                @if let Some(chats) = chats { (chats_view::nav(chats, shown)) }
                div.window-foot {
                    button.btn data-variant="ghost" data-size="sm" type="button" data-action="copy-window-link" {
                        (shell::icon(ICON_LINK)) "Copy link"
                    }
                    @if issue.archived {
                        button.btn data-variant="ghost" data-size="sm" type="button" data-action="unarchive" {
                            (shell::icon(listing::ICON_ROTATE)) "Restore"
                        }
                    } @else {
                        button.btn data-variant="ghost" data-size="sm" type="button" data-action="archive" {
                            (shell::icon(ICON_ARCHIVE)) "Archive"
                        }
                    }
                }
            }
            div.window-main {
                div.window-body tabindex="-1" {
                    (part(TASK, "Details", &issue.identifier, shown, task(data, chats, plan)))
                    @if let Some(plan) = plan {
                        (part("tree", "Tasks", &issue.identifier, shown, plans_view::tree_part(data, plan, chats)))
                    }
                    (part("comments", "Comments", &issue.identifier, shown, html! {
                        (head_text("Comments", html! {}, html! {}))
                        (comments_list(&data.comments, &data.user, &data.teams, &data.questions))
                    }))
                    (part("activity", "Activity", &issue.identifier, shown, html! {
                        (head_text("Activity", html! { "Everything that happened to this card." }, html! {}))
                        (activity_list(&data.activity, &lookup, &data.teams, issue.assignee_id))
                    }))
                    (changes)
                    (artifact_part)
                    (part("runs", "Runs", &issue.identifier, shown, html! {
                        div.window-section data-list hidden[run.is_some()] {
                            (head_text("Runs", html! { "What agent teams did on this card." }, start_run(data, agents)))
                            (runs_list(&data.project.key, &data.runs, &data.usage))
                            @if let Some(team) = data.teams.people(issue.assignee_id) {
                                p.meta { (team.name) " has no runs: its members work outside Aurora." }
                            }
                        }
                        @if let Some(run) = &run { (run) } @else { div data-part hidden {} }
                    }))
                    (part("links", "Links", &issue.identifier, shown, html! {
                        (head_text("Links", html! { "What this card belongs to, waits for and uses." }, html! {}))
                        div.card-links { (relations(data, &data.project.key, &lookup)) }
                    }))
                    @for chat in chats.iter().flat_map(|card| &card.chats) {
                        (window::fetched(&chats_view::section_name(chat), &chat.team, &issue.identifier,
                            &format!("{base}/chats/{}", chat.id), shown))
                    }
                }
            }
            (window::close_button())
            @if let Some(chats) = chats { (chats_view::new_dialog(chats)) }
        }
    }
}

/// An `article.issue`, for the look of what is in it.
fn part(name: &str, title: &str, list: &str, shown: &str, inner: Markup) -> Markup {
    html! {
        article.issue.window-section data-section=(name) aria-label=(title) hidden[name != shown] {
            (window::to_list(list))
            (inner)
        }
    }
}

fn task(data: &IssueData, chats: Option<&CardChats>, plan: Option<&CardPlan>) -> Markup {
    let issue = &data.detail.issue;
    html! {
        div.window-head {
            div {
                h2 #card-title { (issue.title) }
                p.card-badges {
                    @if issue.archived { span.badge data-variant="destructive" { "archived" } }
                    @if issue.blocked {
                        button.badge type="button" data-variant="destructive" data-show="links" { "Blocked" }
                    }
                    (triage_chip(data.detail.readiness.as_ref().and_then(|r| r.status)))
                    @if data.detail.removal.is_some() {
                        span.badge data-variant="destructive" { "Removal requested" }
                    }
                }
            }
            button.btn data-variant="ghost" data-size="icon-sm" type="button" data-action="edit-card"
                aria-controls="card-edit" title="Edit" {
                (shell::icon(ICON_PENCIL))
                span.sr-only { "Edit title and description" }
            }
        }
        @if let Some(plan) = plan { (plans_view::card_summary(data, plan, chats)) }
        p.field-msg #page-msg role="alert" {}
        div.card-split {
            div.card-main {
                (question::block(data.asked.as_ref()))
                (workflow_confirmations(data))
                (workflow_limits(data))
                (blocks::section(&data.blocks, &data.project.key))
                (upcoming_starts(data))
                (people_notice(data))
                div #card-read { (card_words(issue)) }
                (card_editor(issue))
                (original_section(data))
                (now(&data.project.key, &data.runs))
                (latest(&data.comments, &data.teams))
            }
            (fields(data))
        }
    }
}

/// Who is working on the card at the moment.
fn now(key: &str, runs: &[Run]) -> Markup {
    let run = runs.iter().find(|run| run.status.is_active());
    html! {
        div #card-now {
            @if let Some(run) = run {
                @let queued = run.status == RunStatus::Queued;
                div.window-pinned {
                    (run_mark(run))
                    div {
                        strong {
                            (run.agent) @if queued { " is waiting to start" } @else { " is working on it" }
                        }
                        span.meta {
                            "Run " (run.id) " \u{b7} "
                            @if queued { "queued " (when_tag(run.queued_at.unwrap_or(run.created))) }
                            @else { (elapsed(aurora_store::now_millis(), run.started.unwrap_or(run.created))) }
                        }
                    }
                    a.btn data-variant="outline" data-size="sm" href={ "/p/" (key) "/runs/" (run.id) } {
                        "Watch"
                    }
                }
            }
        }
    }
}

fn latest(comments: &[Comment], teams: &Teams) -> Markup {
    let last = comments
        .iter()
        .flat_map(|comment| std::iter::once(comment).chain(&comment.replies))
        .filter(|comment| comment.deleted.is_none())
        .max_by_key(|comment| (comment.created, comment.id));
    let count = comment_count(comments);
    html! {
        div #card-latest {
            @if let Some(comment) = last {
                section.window-block {
                    h3 { "Latest comment" }
                    div.card-comment {
                        (author_mark(teams, &comment.author))
                        div {
                            strong { (comment.author.name) } " " (when_tag(comment.created))
                            @let (quote, text, badges) = question::parts(comment);
                            @if let Some(quote) = quote { blockquote.comment-quote { (quote) } }
                            p {
                                @for (is_mention, piece) in body_pieces(comment, &text) {
                                    @if is_mention { span.mention { (piece) } } @else { (piece) }
                                }
                            }
                            (crate::markdown::badges(&badges))
                        }
                    }
                    div {
                        button.btn data-variant="ghost" data-size="sm" type="button" data-show="comments" {
                            @if count == 1 { "Answer it" } @else { "All " (count) " comments" }
                        }
                    }
                }
            }
        }
    }
}

/// Starting a run is for people, with an agent that may work in the project.
fn start_run(data: &IssueData, agents: &[Agent]) -> Markup {
    let issue = &data.detail.issue;
    if data.user.kind != "human" || issue.archived || agents.is_empty() {
        return html! {};
    }
    let form = html! {
        form.surface-list data-form="card-run" {
            div.field {
                label.label for="card-run-agent" { "Team" }
                select.select #card-run-agent name="agent" {
                    @for agent in agents {
                        option value=(agent.id) selected[Some(agent.user_id) == issue.assignee_id] { (agent.name) }
                    }
                }
            }
            p.field-msg role="alert" {}
            button.btn data-variant="primary" data-size="sm" type="submit" { "Start" }
        }
    };
    html! { div.window-tools.card-start { (folded("Start a run", None, form)) } }
}

/// One run, shown in place of the list of runs.
pub fn run_part(data: &RunPageData) -> Markup {
    let run = &data.detail.run;
    html! {
        div.window-section data-part data-issue-number=(run.issue_number) {
            button.window-back type="button" data-action="card-runs" {
                (shell::icon(ICON_BACK)) "Runs"
            }
            p.field-msg #run-msg role="alert" {}
            div.run-page {
                (started_by(run))
                (run_fragment(data))
                (output_panel("run-output", Some(run), &data.detail.output_tail))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_frame_can_be_filled_and_closed() {
        let frame = frame().into_string();
        for wanted in [
            r#"id="card-panel""#,
            "data-sections",
            r#"class="window-box""#,
            r#"data-action="close-window""#,
            r#"id="card-panel-leave""#,
        ] {
            assert!(frame.contains(wanted), "{wanted} is missing");
        }
    }
}
