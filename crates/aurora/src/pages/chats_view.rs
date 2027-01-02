//! The chats of a card: the lines of the card window's list, the dialog that
//! starts one, and one chat (see `aurora_store::card_chats`).

use aurora_store::agents::Agent;
use aurora_store::card_chats::planning::{FIRST_MESSAGE, NEW_PLANNER};
use aurora_store::card_chats::{Chat, ChatDetail, Message};
use aurora_store::plan_approval::{Pending, PendingTask};
use aurora_store::runs::RunStatus;
use maud::{Markup, html};

use super::project_settings_view::head_text;
use super::{listing, plans_view, shell, window};
use crate::ai_tools::Choice;
use crate::markdown;

/// What a person's card window offers: their chats and who can be asked.
pub struct CardChats {
    pub chats: Vec<Chat>,
    pub teams: Vec<Agent>,
    /// The team planning starts with, on a card that is still an idea; see
    /// [`aurora_store::card_chats::planning::planner`].
    pub planner: Option<i64>,
}

const DIALOG: &str = "card-chat-new";

pub(super) fn section_name(chat: &Chat) -> String {
    format!("chat-{}", chat.id)
}

pub(super) fn nav(card: &CardChats, shown: &str) -> Markup {
    html! {
        div.window-group {
            p { "Chats" }
            @for chat in &card.chats {
                (window::line(&section_name(chat), shown, html! {
                    (shell::icon(listing::ICON_BOT))
                    span { (chat.team) }
                }))
            }
            button type="button" data-action="open-dialog" data-dialog=(DIALOG) {
                (shell::icon(listing::ICON_BOT))
                span { "Ask a team\u{2026}" }
            }
        }
    }
}

/// The way into the planning of a card that is still an idea.
pub(super) fn plan_button(card: &CardChats) -> Markup {
    html! {
        // Planning goes on with a team that can add the subtasks.
        @if let Some(chat) = card.chats.iter().rev().find(|chat| {
            card.teams.iter().any(|team| team.id == chat.agent_id && team.creates_tasks)
        }) {
            button.btn data-variant="primary" data-size="sm" type="button"
                data-show=(section_name(chat)) { "Continue planning" }
        } @else {
            button.btn data-variant="primary" data-size="sm" type="button"
                data-action="open-dialog" data-dialog=(DIALOG) { "Start planning" }
        }
    }
}

pub(super) fn new_dialog(card: &CardChats) -> Markup {
    html! {
        dialog.dialog id=(DIALOG) aria-labelledby="card-chat-new-h" {
            div {
                header {
                    h2 #card-chat-new-h { "Ask a team" }
                    p { "It answers in a chat on this card." }
                }
                @if card.teams.is_empty() && card.planner != Some(NEW_PLANNER) {
                    section {
                        p { "No agent team works in this project yet." }
                    }
                    footer {
                        button.btn type="button" data-variant="outline" data-action="close-dialog" {
                            "Cancel"
                        }
                        a.btn data-variant="primary" href="/agents" data-leave { "Set up a team" }
                    }
                } @else {
                    form data-form="chat-new" {
                        section {
                            label.label for="card-chat-team" { "Team" }
                            select.select #card-chat-team name="agent" {
                                @if card.planner == Some(NEW_PLANNER) {
                                    option value=(NEW_PLANNER) { "planner" }
                                }
                                @for team in &card.teams {
                                    option value=(team.id) selected[card.planner == Some(team.id)] {
                                        (team.name)
                                    }
                                }
                            }
                            p.field-msg role="alert" {}
                        }
                        footer {
                            button.btn type="button" data-variant="outline" data-action="close-dialog" {
                                "Cancel"
                            }
                            button.btn type="submit" data-variant="primary" { "Start chat" }
                        }
                    }
                }
            }
        }
    }
}

/// The team's words, its marks shown as badges.
fn said(body: &str) -> Markup {
    let shown = aurora_store::marks::in_message(body);
    html! {
        (markdown::render(&shown.text))
        (markdown::badges(&shown.badges))
    }
}

fn message(message: &Message) -> Markup {
    let mine = !message.from_team;
    html! {
        div data-slot="message" data-align=[mine.then_some("end")] {
            div data-slot="message-content" {
                div data-slot="bubble" data-variant=(if mine { "muted" } else { "ghost" })
                    data-align=[mine.then_some("end")] {
                    div data-slot="bubble-content" {
                        @if mine { p.chat-said { (message.body) } }
                        @else { (said(&message.body)) }
                        @if message.comment_id.is_some() {
                            p.meta { "Posted to the card\u{2019}s comments" }
                        }
                    }
                }
            }
        }
    }
}

fn asked_task(project: &str, task: &PendingTask) -> Markup {
    html! {
        li {
            div.tree-row {
                a href={ "/p/" (project) "/" (task.number) } {
                    span.ident { (project) "-" (task.number) } " " (task.title)
                }
                span.meta {
                    (task.team.as_deref().unwrap_or("no team"))
                    @if !task.waits_for.is_empty() {
                        " \u{b7} waits for "
                        @for (i, number) in task.waits_for.iter().enumerate() {
                            @if i > 0 { ", " }
                            (project) "-" (number)
                        }
                    }
                }
            }
            @if let Some(text) = task.description.as_deref().filter(|d| !d.trim().is_empty()) {
                details {
                    summary { "Description" }
                    p.chat-said { (text) }
                }
            }
        }
    }
}

/// The plan the team asked the person to approve, with the button.
fn approval(chat: &Chat, plan: &Pending, standing: &plans_view::Standing) -> Markup {
    let project = &chat.project;
    let top = plan.tasks.first().map_or(1, |task| task.depth);
    html! {
        div.card-chat-plan data-plan-ask {
            h3 {
                @if plan.whole { "The plan waits for your approval" }
                @else { "New tasks wait for your approval" }
            }
            div.tree {
                ul {
                    @for task in &plan.tasks {
                        // Indented by level, in one list.
                        @if task.depth == top { (asked_task(project, task)) }
                        @else { li { ul { (asked_task(project, task)) } } }
                    }
                }
            }
            (plans_view::blocker_notices(project, standing))
            (plans_view::approve_button(&plan.fingerprint, !plan.whole, standing))
        }
    }
}

/// How the run for the newest message stands, when it left no answer.
fn state(detail: &ChatDetail) -> Markup {
    let Some(turn) = &detail.turn else {
        return html! {};
    };
    let team = &detail.chat.team;
    let answered = detail.messages.last().is_some_and(|last| last.from_team);
    let run = format!("/p/{}/runs/{}", detail.chat.project, turn.run_id);
    html! {
        @match turn.status {
            RunStatus::Queued => {
                p.meta { (team) " will answer when it is free. " a href=(run) { "Run " (turn.run_id) } }
            }
            RunStatus::Starting | RunStatus::Running => {
                p.meta { (team) " is answering\u{2026} " a href=(run) { "Watch" } }
            }
            RunStatus::Succeeded if answered => {}
            status => {
                div.alert data-variant="destructive" {
                    (shell::icon(listing::ICON_WARN))
                    h2 { (team) " did not answer" }
                    section {
                        p {
                            @if let Some(error) = &turn.error { (error) }
                            @else if status == RunStatus::Canceled { "The run was canceled." }
                            @else { "The run ended without an answer." }
                        }
                        p { a href=(run) { "Open run " (turn.run_id) } " \u{b7} send a message to try again." }
                    }
                }
            }
        }
    }
}

/// The planning team has no AI tool it can run.
pub(super) struct NoTool {
    pub choices: Vec<Choice>,
    /// Only the owner changes a team.
    pub owner: bool,
}

fn no_tool_notice(detail: &ChatDetail, no_tool: &NoTool) -> Markup {
    let team = &detail.chat.team;
    html! {
        div.alert {
            (shell::icon(listing::ICON_WARN))
            h2 { "No AI tool chosen" }
            section {
                @if !no_tool.owner {
                    p { (team) " needs an AI tool. Ask the owner to open this chat and choose one." }
                } @else if no_tool.choices.is_empty() {
                    p {
                        (team) " needs an AI tool, and none was found. Install Claude Code on the \
                         computer Aurora runs on, or connect a computer that has it."
                    }
                    div.card-chat-foot {
                        button.btn type="button" data-variant="primary" data-size="sm"
                            data-action="reload-part" { "Check again" }
                        a.btn data-variant="outline" data-size="sm" href="/settings/workers"
                            data-leave { "Connect a computer" }
                    }
                } @else {
                    p { (team) " needs one of your AI tools." }
                    form data-form="chat-tool" data-chat=(detail.chat.id) {
                        div.card-chat-foot {
                            select.select name="choice" aria-label="AI tool" {
                                @for choice in &no_tool.choices {
                                    option value=(choice.value) { (choice.label) }
                                }
                            }
                            button.btn type="submit" data-variant="primary" data-size="sm" {
                                "Use it"
                            }
                        }
                        p.field-msg role="alert" {}
                    }
                }
            }
        }
    }
}

/// For a planning that did not start by itself: no runner or no tool when the
/// chat was opened.
fn start_button(chat: &Chat) -> Markup {
    html! {
        form data-form="chat-say" data-chat=(chat.id) {
            input type="hidden" name="body" value=(FIRST_MESSAGE);
            button.btn type="submit" data-variant="primary" data-size="sm" { "Start planning" }
            p.field-msg role="alert" {}
        }
    }
}

/// One chat, fetched into its section of the card window. `unstarted`: see
/// [`aurora_store::card_chats::planning::is_unstarted`].
pub(super) fn part(
    detail: &ChatDetail,
    no_tool: Option<&NoTool>,
    unstarted: bool,
    standing: Option<&plans_view::Standing>,
) -> Markup {
    let chat = &detail.chat;
    let team = &chat.team;
    let waiting = detail
        .turn
        .as_ref()
        .is_some_and(|turn| turn.status.is_active());
    html! {
        div.window-section data-part data-issue-number=(chat.number) {
            (head_text(&format!("Chat with {team}"), html! {
                "You and " (team) ". Separate from the comments. Kept with this card, \
                 so you can continue it later."
            }, html! {}))
            div.card-chat data-chat=(chat.id) {
                @if let Some(no_tool) = no_tool { (no_tool_notice(detail, no_tool)) }
                div.chat {
                    div.chat-viewport tabindex="0" {
                        div.chat-content data-chat-log role="log" aria-label={ "Chat with " (team) }
                            data-waiting[waiting] {
                            @if unstarted && no_tool.is_none() {
                                (start_button(chat))
                            } @else if detail.messages.is_empty() {
                                p.meta { "Nothing said yet. Write what you want to settle." }
                            }
                            @for said in &detail.messages { (message(said)) }
                            (state(detail))
                            @if let (Some(plan), Some(standing)) = (&detail.approval, standing) {
                                (approval(chat, plan, standing))
                            }
                        }
                    }
                }
                details {
                    summary { "What " (team) " is told first" }
                    @if detail.rules.is_empty() {
                        p {
                            "The card, this chat, and that "
                            @if detail.plans { "it may add subtasks under this card. " }
                            @else { "it only answers. " }
                            (team) " has no chat rules of its own yet; the owner adds them under Settings \u{203a} Teams."
                        }
                    } @else {
                        p.chat-said { (detail.rules) }
                    }
                }
                form data-form="chat-say" data-chat=(chat.id) {
                    textarea.textarea name="body" rows="3" maxlength="8000" required
                        aria-label={ "Message to " (team) } placeholder={ "Ask " (team) } {}
                    div.card-chat-foot {
                        span.meta { "Enter sends. Shift+Enter adds a line." }
                        button.btn type="submit" data-variant="outline" data-size="sm" { "Send" }
                    }
                    p.field-msg role="alert" {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use aurora_store::card_chats::Turn;

    use super::*;

    fn detail(status: RunStatus, from_team: bool) -> ChatDetail {
        ChatDetail {
            chat: Chat {
                id: 4,
                project: "AA".into(),
                number: 1,
                agent_id: 2,
                team: "UI".into(),
                person_id: 1,
                created: 0,
            },
            messages: vec![Message {
                id: 1,
                from_team,
                body: "<b>Blue</b>".into(),
                comment_id: from_team.then_some(9),
                created: 0,
            }],
            turn: Some(Turn {
                run_id: 7,
                status,
                error: None,
            }),
            rules: String::new(),
            plans: false,
            approval: None,
        }
    }

    #[test]
    fn a_planner_without_a_tool_says_what_can_be_done() {
        let shown = |choices: Vec<Choice>, owner| {
            let no_tool = NoTool { choices, owner };
            part(
                &detail(RunStatus::Failed, false),
                Some(&no_tool),
                false,
                None,
            )
            .into_string()
        };
        let choice = || Choice {
            value: "server/claude/sonnet".into(),
            label: "Claude Code, Sonnet".into(),
        };
        let offered = shown(vec![choice()], true);
        for wanted in ["No AI tool chosen", "Claude Code, Sonnet", "Use it"] {
            assert!(offered.contains(wanted), "{wanted} is missing: {offered}");
        }
        let nothing = shown(Vec::new(), true);
        for wanted in ["none was found", "Check again", "/settings/workers"] {
            assert!(nothing.contains(wanted), "{wanted} is missing: {nothing}");
        }
        let member = shown(vec![choice()], false);
        assert!(member.contains("Ask the owner"), "{member}");
        assert!(!member.contains("Use it"), "{member}");
    }

    #[test]
    fn a_chat_shows_what_was_said_and_how_the_answer_stands() {
        let waiting = part(&detail(RunStatus::Running, false), None, false, None).into_string();
        for wanted in [
            "data-part",
            "data-waiting",
            "UI is answering",
            "&lt;b&gt;Blue",
        ] {
            assert!(waiting.contains(wanted), "{wanted} is missing: {waiting}");
        }
        let answered = part(&detail(RunStatus::Succeeded, true), None, false, None).into_string();
        assert!(answered.contains("Posted to the card"), "{answered}");
        assert!(!answered.contains("did not answer"), "{answered}");
        let failed = part(&detail(RunStatus::Failed, false), None, false, None).into_string();
        assert!(failed.contains("UI did not answer"), "{failed}");
        assert!(!failed.contains("No AI tool chosen"), "{failed}");
    }
}
