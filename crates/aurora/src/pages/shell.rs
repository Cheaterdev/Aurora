//! The frame around every page: the icon sidebar and the slim top bar. The
//! icons are Aurora's own, drawn by the server. Every sidebar entry holds its
//! name as text, which the stylesheet shows as a tooltip on hover and focus.

use aurora_store::auth::Role;
use aurora_store::preferences::Theme;
use maud::{Markup, html};

use super::view::Frame;
use super::{inbox, listing, notifications};

/// One entry of the sidebar.
struct Entry {
    name: &'static str,
    /// What follows `/p/{key}` for a project entry, else the whole address.
    path: &'static str,
    /// The outline, as the data of one SVG path on a 24 by 24 grid.
    icon: &'static str,
    /// The pages that mark this entry as current. The first is the entry's own.
    pages: &'static [&'static str],
}

/// The entries only the owner sees, by address.
const OWNER_ONLY: [&str; 1] = ["/workers"];

/// The entries only people see: a member's Settings holds their API keys,
/// which an agent user has no page for.
const PEOPLE_ONLY: [&str; 1] = ["/settings"];

const GLOBAL: [Entry; 11] = [
    Entry {
        name: "Inbox",
        path: "/inbox",
        icon: listing::ICON_INBOX,
        pages: &["inbox"],
    },
    Entry {
        name: "Dashboard",
        path: "/dashboard",
        icon: "M4 4h6v9H4z M14 4h6v5h-6z M14 13h6v7h-6z M4 17h6v3H4z",
        pages: &["dashboard"],
    },
    Entry {
        name: "All projects",
        path: "/?list=1",
        icon: "M4 4h6v6H4z M14 4h6v6h-6z M4 14h6v6H4z M14 14h6v6h-6z",
        pages: &["home"],
    },
    Entry {
        name: "Runs",
        path: "/runs",
        icon: "M12 3a9 9 0 1 0 0 18 9 9 0 1 0 0-18z M10 8.5l6 3.5-6 3.5z",
        pages: &["runs", "run"],
    },
    Entry {
        name: "Dashboards",
        path: "/dashboards",
        icon: "M4 20h16 M6 20v-7 M12 20V5 M18 20v-10",
        pages: &["dashboards"],
    },
    Entry {
        name: "Agents",
        path: "/agents",
        icon: listing::ICON_BOT,
        pages: &["agents", "agent", "contexts"],
    },
    Entry {
        name: "Workers",
        path: "/workers",
        icon: ICON_WORKERS,
        pages: &["workers"],
    },
    Entry {
        name: "MCP",
        path: "/mcp-setup",
        icon: ICON_MCP,
        pages: &["mcp-setup"],
    },
    Entry {
        name: "Notifications",
        path: "/notifications",
        icon: listing::ICON_BELL,
        pages: &["notifications"],
    },
    Entry {
        name: "Appearance",
        path: "/appearance",
        icon: "M12 3a9 9 0 1 0 0 18 9 9 0 1 0 0-18z M12 3v18 M12 8h7.5 M12 12h9 M12 16h7.5",
        pages: &["appearance"],
    },
    Entry {
        name: "Settings",
        path: "/settings",
        icon: ICON_SETTINGS,
        pages: &["settings"],
    },
];

const PROJECT: [Entry; 10] = [
    Entry {
        name: "Board",
        path: "",
        icon: "M4 4h16v16H4z M9 8v8 M12 8v4 M15 8v6",
        pages: &["board", "issue", "run"],
    },
    Entry {
        name: "Initiatives",
        path: "/initiatives",
        icon: "M6 21V4 M6 4h12l-3 4 3 4H6",
        pages: &["initiatives", "initiative"],
    },
    Entry {
        name: "Documents",
        path: "/documents",
        icon: "M6 3h8l4 4v14H6z M14 3v4h4 M9 12h6 M9 16h6",
        pages: &["documents", "document", "history", "revision"],
    },
    Entry {
        name: "Ideas",
        path: "/ideas",
        icon: "M9 17c0-3-3-4-3-8a6 6 0 0 1 12 0c0 4-3 5-3 8z M10 21h4",
        pages: &["ideas", "idea", "idea-graph"],
    },
    Entry {
        name: "Graph",
        path: "/graph",
        icon: "M3 4h6v5H3z M15 9.5h6v5h-6z M3 15h6v5H3z M9 6.5c4 0 2 5.5 6 5.5 M9 17.5c4 0 2-5.5 6-5.5",
        pages: &["graph"],
    },
    Entry {
        name: "Areas",
        path: "/areas",
        icon: "M3 7l6-3 6 3 6-3v13l-6 3-6-3-6 3z M9 4v13 M15 7v13",
        pages: &["areas"],
    },
    Entry {
        name: "Contexts",
        path: "/contexts",
        icon: "M5 4h14v16H5z M8 8h8 M8 12h8 M8 16h5",
        pages: &["project-contexts"],
    },
    Entry {
        name: "Automations",
        path: "/automations",
        icon: "M13 3L5 14h6l-1 7 9-12h-6z",
        pages: &["automations"],
    },
    Entry {
        name: "Workflows",
        path: "/workflows",
        icon: "M6 3a3 3 0 1 0 0 6 3 3 0 1 0 0-6z M18 15a3 3 0 1 0 0 6 3 3 0 1 0 0-6z M9 6h5a4 4 0 0 1 4 4v5",
        pages: &["workflows"],
    },
    Entry {
        name: "Webhooks",
        path: "/webhooks",
        icon: "M4 12h12 M12 7l5 5-5 5 M20 5v14",
        pages: &["webhooks"],
    },
];

const LOGO: &str = "M7 8.5a3.5 3.5 0 1 0 0 7 3.5 3.5 0 1 0 0-7z M14 8h7v8h-7z";
pub(super) const ICON_MCP: &str = "M8 3v4 M16 3v4 M6 7h12v4a6 6 0 0 1-12 0z M12 17v4";
/// A screen on a stand: a machine that runs agents.
pub(super) const ICON_WORKERS: &str = "M3 4h18v12H3z M8 20h8 M12 16v4";
/// Three sliders: settings.
const ICON_SETTINGS: &str =
    "M4 6h9 M17 6h3 M15 4v4 M4 12h3 M11 12h9 M9 10v4 M4 18h11 M19 18h1 M17 16v4";

/// Whether the person of the frame sees this entry.
fn shown(frame: &Frame<'_>, entry: &Entry) -> bool {
    let role = frame.user.map(|user| user.role);
    if OWNER_ONLY.contains(&entry.path) {
        return role == Some(Role::Owner);
    }
    if PEOPLE_ONLY.contains(&entry.path) {
        return role.is_some_and(|role| role != Role::Agent);
    }
    true
}

/// Decoration only: the name beside it is what is read out.
pub(super) fn icon(data: &str) -> Markup {
    html! {
        svg.icon viewBox="0 0 24 24" aria-hidden="true" focusable="false" {
            path d=(data) {}
        }
    }
}

fn is_current(frame: &Frame<'_>, entry: &Entry) -> bool {
    entry.pages.contains(&frame.page)
}

fn link(frame: &Frame<'_>, entry: &Entry, href: &str) -> Markup {
    html! {
        a.rail-link href=(href) aria-current=[is_current(frame, entry).then_some("page")] {
            (icon(entry.icon))
            span.rail-name { (entry.name) }
        }
    }
}

/// The number an entry carries and the word after it: unread notifications,
/// items waiting in the inbox.
fn counted(entry: &Entry) -> Option<(i64, &'static str)> {
    match entry.path {
        "/notifications" => Some((notifications::unread(), "unread")),
        "/inbox" => Some((inbox::waiting(), "waiting")),
        _ => None,
    }
}

fn counted_link(frame: &Frame<'_>, entry: &Entry, count: i64, word: &str) -> Markup {
    html! {
        a.rail-link.counted-link href=(entry.path)
            aria-current=[is_current(frame, entry).then_some("page")] {
            (icon(entry.icon))
            span.rail-name {
                (entry.name)
                @if count > 0 {
                    " " span.chip.unread-count { (count) " " (word) }
                }
            }
            // The number on the icon; the name above already says it.
            @if count > 0 {
                span.rail-badge aria-hidden="true" {
                    @if count > 99 { "99+" } @else { (count) }
                }
            }
        }
    }
}

/// Nothing for a page with neither a person nor a project.
pub(super) fn sidebar(frame: &Frame<'_>) -> Markup {
    html! {
        @if frame.user.is_some() || frame.project.is_some() {
            div.rail {
                a.rail-link.brand href="/" {
                    (icon(LOGO))
                    span.rail-name { "Aurora" }
                }
                @if let Some(project) = frame.project {
                    nav.project-nav aria-label="Project" data-project-key=(project.key) {
                        @for entry in &PROJECT {
                            (link(frame, entry, &format!("/p/{}{}", project.key, entry.path)))
                        }
                    }
                } @else if frame.user.is_some() {
                    nav.project-nav aria-label="Project" data-remember-project="rail" hidden {}
                    template #remembered-project-links {
                        @for entry in &PROJECT {
                            a data-project-path=(entry.path) {
                                (icon(entry.icon))
                                span.rail-name { (entry.name) }
                            }
                        }
                    }
                }
                @if let Some(user) = frame.user {
                    nav.main-nav aria-label="Main" data-nav-user=(user.id) {
                        @for entry in GLOBAL.iter().filter(|e| shown(frame, e)) {
                            @if let Some((count, word)) = counted(entry) {
                                (counted_link(frame, entry, count, word))
                            } @else {
                                (link(frame, entry, entry.path))
                            }
                        }
                    }
                }
            }
        }
    }
}

fn menu_link(frame: &Frame<'_>, entry: &Entry, href: &str) -> Markup {
    let (count, word) = counted(entry).unwrap_or((0, ""));
    html! {
        a.btn.menu-link data-variant="ghost" href=(href)
            aria-current=[is_current(frame, entry).then_some("page")] {
            (icon(entry.icon))
            (entry.name)
            @if count > 0 { " (" (count) " " (word) ")" }
        }
    }
}

/// The pages of the sidebar as a menu for phones, where the rail is hidden. It
/// is a `details`, so it opens without script.
fn nav_menu(frame: &Frame<'_>) -> Markup {
    html! {
        @if frame.user.is_some() || frame.project.is_some() {
            details.nav-menu {
                summary.btn data-variant="outline" { "Menu" }
                nav.menu-panel aria-label="Pages" {
                    a.btn.menu-link data-variant="ghost" href="/" { (icon(LOGO)) "Aurora" }
                    @if frame.user.is_some() {
                        @for entry in GLOBAL.iter().filter(|e| shown(frame, e)) {
                            (menu_link(frame, entry, entry.path))
                        }
                    }
                    @if let Some(project) = frame.project {
                        @for entry in &PROJECT {
                            (menu_link(frame, entry, &format!("/p/{}{}", project.key, entry.path)))
                        }
                    } @else if frame.user.is_some() {
                        div.project-menu-links data-remember-project="menu" hidden {}
                    }
                }
            }
        }
    }
}

/// Project, then the section the page belongs to. The section is a link only
/// on a page below the section's own.
fn location(frame: &Frame<'_>) -> Markup {
    let project_entry = frame.project.and_then(|p| {
        PROJECT
            .iter()
            .find(|e| is_current(frame, e))
            .map(|e| (p, e))
    });
    let global_entry = GLOBAL.iter().find(|e| is_current(frame, e));
    let section = match (project_entry, global_entry) {
        (Some((project, entry)), _) => Some((entry, format!("/p/{}{}", project.key, entry.path))),
        (None, Some(entry)) => Some((entry, entry.path.to_string())),
        (None, None) => None,
    };
    html! {
        nav.top-crumbs aria-label="Location" {
            ol {
                @if let Some(project) = frame.project {
                    li {
                        a.project-link href={ "/p/" (project.key) } title=(project.name) {
                            span.key { (project.key) }
                            " "
                            (project.name)
                        }
                    }
                }
                // A section's name is never cut; a page's own title may be.
                li class=[section.is_some().then_some("section")] {
                    @match &section {
                        Some((entry, href)) if entry.pages.first() != Some(&frame.page) => {
                            a href=(href) { (entry.name) }
                        }
                        Some((entry, _)) => { span { (entry.name) } }
                        None => { span title=(frame.title) { (frame.title) } }
                    }
                }
            }
        }
    }
}

/// The command search. Only the script opens it, and it copies the pages it
/// offers from the sidebar, so the two cannot differ.
pub(super) fn command_search() -> Markup {
    html! {
        dialog #command-search.command-search aria-label="Jump to a card or page" {
            div.command-head {
                label.sr-only for="command-q" { "Card words or number, or a page name" }
                input #command-q type="search" maxlength="200" autocomplete="off"
                    placeholder="Search cards or jump to a page";
                button type="button" data-action="close-command" { "Close" }
            }
            p.hint #command-status role="status" {}
            div.command-results {
                section #command-pages-part aria-labelledby="command-pages-h" {
                    h2 #command-pages-h { "Pages" }
                    ul #command-pages {}
                }
                section #command-cards-part aria-labelledby="command-cards-h" hidden {
                    h2 #command-cards-h { "Cards" }
                    ul #command-cards {}
                }
                p #command-all-part hidden { a #command-all href="/search" {} }
            }
        }
    }
}

pub(super) fn sparkles(count: usize) -> Markup {
    html! {
        span.aurora-sparkles aria-hidden="true" data-sparkle-field {
            @for _ in 0..count {
                span.aurora-spark {}
            }
        }
    }
}

pub(super) fn top_bar(frame: &Frame<'_>, theme: Theme) -> Markup {
    html! {
        header.topbar {
            (nav_menu(frame))
            @if frame.user.is_none() && frame.project.is_none() {
                a.brand href="/" { "Aurora" }
            } @else {
                (location(frame))
            }
            @if let Some(actions) = &frame.actions {
                div.page-actions { (actions) }
            }
            @if frame.user.is_some() {
                // The script opens the command search instead of following it.
                a #search-button.btn.search-open data-variant="outline" href="/search"
                    aria-keyshortcuts="Control+K Meta+K /"
                    title="Search. Ctrl+K, Cmd+K or /" {
                    "Search"
                    kbd aria-hidden="true" { "Ctrl K" }
                }
            }
            @if let Some(user) = frame.user {
                details.user-menu {
                    summary.btn data-variant="ghost" title=(user.name) { (user.name) }
                    div.menu {
                        a.btn href="/appearance" data-variant="ghost" { "Appearance" }
                        button.btn type="button" data-variant="ghost" data-action="sign-out" { "Sign out" }
                    }
                }
            }
            @if theme == Theme::Aurora {
                div.aurora-line aria-hidden="true" {}
            }
            @if theme == Theme::Aurora || frame.page == "appearance" {
                (sparkles(64))
            }
        }
    }
}
