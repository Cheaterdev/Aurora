//! The parts the list pages of a project share, after the projects page: a
//! head with the title, a summary and the tools, a filter, tiles, a dashed
//! "New" row that opens a dialog, a menu per row, and the library's dialog.
//! `assets/app.js` does the filtering and opens the dialogs.

use maud::{Markup, html};

use super::shell;

pub(super) const ICON_SEARCH: &str = "M11 4a7 7 0 1 0 0 14 7 7 0 1 0 0-14z M20 20l-3.5-3.5";
pub(super) const ICON_PLUS: &str = "M12 5v14 M5 12h14";
pub(super) const ICON_MINUS: &str = "M6 12h12";
pub(super) const ICON_QUESTION: &str = "M7.5 8.5a4.5 4.5 0 1 1 6.5 4c-1.4.7-2 1.4-2 3 M12 20h.01";
pub(super) const ICON_BRANCH: &str = "M6 3a2 2 0 1 0 0 4 2 2 0 1 0 0-4z M6 17a2 2 0 1 0 0 4 2 2 0 1 0 0-4z M18 6a2 2 0 1 0 0 4 2 2 0 1 0 0-4z M6 7v10 M18 10a6 6 0 0 1-6 6H6";
pub(super) const ICON_MORE: &str = "M4.5 12a1 1 0 1 0 2 0a1 1 0 1 0-2 0z M11 12a1 1 0 1 0 2 0a1 1 0 1 0-2 0z M17.5 12a1 1 0 1 0 2 0a1 1 0 1 0-2 0z";
pub(super) const ICON_FILTER: &str = "M4 5h16l-6 7.5V19l-4-2v-4.5z";
pub(super) const ICON_CLOSE: &str = "M18 6L6 18 M6 6l12 12";
pub(super) const ICON_EDIT: &str = "M12 20h9 M16.5 3.5a2.1 2.1 0 0 1 3 3L7 19l-4 1 1-4z";
pub(super) const ICON_TRASH: &str = "M4 7h16 M9 7V4h6v3 M6 7l1 13h10l1-13";
pub(super) const ICON_LOG: &str = "M4 6h16 M4 12h10 M4 18h13";
pub(super) const ICON_SEND: &str = "M22 2 11 13 M22 2l-7 20-4-9-9-4z";
pub(super) const ICON_INFO: &str = "M12 3a9 9 0 1 0 0 18 9 9 0 1 0 0-18z M12 11v5 M12 8h.01";
pub(super) const ICON_WARN: &str = "M12 3 2 20h20z M12 10v4 M12 17h.01";
pub(super) const ICON_ZAP: &str = "M13 2 4 14h7l-1 8 9-12h-7z";
pub(super) const ICON_HOOK: &str = "M18 16.98h-5.99c-1.1 0-1.95.94-2.48 1.9A4 4 0 0 1 2 17c.01-.7.2-1.4.57-2 M6 17l3.13-5.78c.53-.97.1-2.18-.5-3.1a4 4 0 1 1 6.89-4.06 M12 6l3.13 5.73C15.66 12.7 16.9 13 18 13a4 4 0 0 1 0 8";
pub(super) const ICON_IDEA: &str = "M9 17c0-3-3-4-3-8a6 6 0 0 1 12 0c0 4-3 5-3 8z M10 21h4";
pub(super) const ICON_TREE: &str = "M5 4v15h6 M5 9h6 M14 7h6v4h-6z M14 17h6v4h-6z";
pub(super) const ICON_GRAPH: &str = "M6 3.5a2.5 2.5 0 1 0 0 5 2.5 2.5 0 1 0 0-5z M18 5.5a2.5 2.5 0 1 0 0 5 2.5 2.5 0 1 0 0-5z M9 15.5a2.5 2.5 0 1 0 0 5 2.5 2.5 0 1 0 0-5z M8.3 7.2l7.3.4 M7 8.4l1.4 7.2 M16.5 10l-5.6 6.4";
pub(super) const ICON_AT: &str =
    "M12 8a4 4 0 1 0 0 8 4 4 0 1 0 0-8z M16 8v5a3 3 0 0 0 6 0v-1a10 10 0 1 0-4 8";
pub(super) const ICON_DOC: &str = "M6 3h8l4 4v14H6z M14 3v4h4 M9 12h6 M9 16h6";
pub(super) const ICON_DOCS: &str = "M8 3h7l4 4v12H8z M15 3v4h4 M5 7v14h11";
pub(super) const ICON_FOLDERS: &str = "M4 7h5l2 2h9v10H4z M7 4h4l2 2h8v2";
pub(super) const ICON_FLAG: &str = "M6 21V4 M6 4h12l-3 4 3 4H6";
pub(super) const ICON_BOT: &str = "M6 9h12a2 2 0 0 1 2 2v7a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2v-7a2 2 0 0 1 2-2z M12 9V4 M9 13v2 M15 13v2";
pub(super) const ICON_PEOPLE: &str = "M9 4a3.5 3.5 0 1 0 0 7 3.5 3.5 0 1 0 0-7z M2.5 20a6.5 6.5 0 0 1 13 0 M16 4.5a3.5 3.5 0 0 1 0 6.5 M18 14.5a6.5 6.5 0 0 1 3.5 5.5";
pub(super) const ICON_KEY: &str = "M8 8a4 4 0 1 0 0 8 4 4 0 1 0 0-8z M12 12h9 M18 12v4 M21 12v3";
pub(super) const ICON_BELL: &str = "M6 17v-6a6 6 0 0 1 12 0v6 M4 17h16 M10 20h4";
pub(super) const ICON_CHECK_ALL: &str = "M2 12l5 5L18 6 M12 16l1 1 9-11";
pub(super) const ICON_PAUSE: &str = "M9 5v14 M15 5v14";
pub(super) const ICON_INBOX: &str = "M3 13l3-8h12l3 8v6H3z M3 13h5l1.5 3h5L16 13h5";
pub(super) const ICON_HAND: &str = "M8 13V5a1.5 1.5 0 0 1 3 0v6 M11 10V4a1.5 1.5 0 0 1 3 0v6 M14 10V5.5a1.5 1.5 0 0 1 3 0V14a7 7 0 0 1-7 7h-.5a6 6 0 0 1-4.7-2.3L3.5 15.5a1.6 1.6 0 0 1 2.4-2.1L8 15";
pub(super) const ICON_FLOW: &str = "M4.5 3h4A1.5 1.5 0 0 1 10 4.5v3A1.5 1.5 0 0 1 8.5 9h-4A1.5 1.5 0 0 1 3 7.5v-3A1.5 1.5 0 0 1 4.5 3z M15.5 15h4a1.5 1.5 0 0 1 1.5 1.5v3a1.5 1.5 0 0 1-1.5 1.5h-4a1.5 1.5 0 0 1-1.5-1.5v-3a1.5 1.5 0 0 1 1.5-1.5z M6.5 9v4a2 2 0 0 0 2 2H14";
pub(super) const ICON_PLAY: &str = "M7 4l13 8-13 8z";
pub(super) const ICON_EYE: &str =
    "M2 12s3.5-7 10-7 10 7 10 7-3.5 7-10 7S2 12 2 12z M12 9a3 3 0 1 0 0 6 3 3 0 1 0 0-6z";
pub(super) const ICON_ROTATE: &str = "M20 11a8 8 0 1 0-2.3 5.7 M20 4v7h-7";
pub(super) const ICON_BAN: &str = "M12 3a9 9 0 1 0 0 18 9 9 0 1 0 0-18z M5.6 5.6l12.8 12.8";
pub(super) const ICON_COPY: &str = "M10 8h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2h-8a2 2 0 0 1-2-2v-8a2 2 0 0 1 2-2z M16 8V5a1 1 0 0 0-1-1H5a1 1 0 0 0-1 1v10a1 1 0 0 0 1 1h3";
pub(super) const ICON_WRENCH: &str =
    "M14.7 6.3a4 4 0 0 0 5 5L21 13l-8 8-3-3 8-8z M14.7 6.3 12 9 M3 21l6-6";
pub(super) const ICON_BROOM: &str = "M19 3l-7 7 M8 11l5 5-2 5H5l-2-6z M7 17l1 4 M10 17v4";
pub(super) const ICON_BRAIN: &str = "M9 4a3 3 0 0 0-3 3 3 3 0 0 0-2 5 3 3 0 0 0 2 5 3 3 0 0 0 6 1V5a2 2 0 0 0-3-1z M15 4a3 3 0 0 1 3 3 3 3 0 0 1 2 5 3 3 0 0 1-2 5 3 3 0 0 1-6 1";
pub(super) const ICON_POWER: &str = "M12 3v8 M6.3 6.3a8 8 0 1 0 11.4 0";
pub(super) const ICON_TERMINAL: &str = "M4 17l6-5-6-5 M12 19h8";
pub(super) const ICON_PLUG: &str = "M9 3v5 M15 3v5 M6 8h12v3a6 6 0 0 1-12 0z M12 17v4";
pub(super) const ICON_DOWNLOAD: &str = "M12 4v11 M7 11l5 5 5-5 M5 20h14";
pub(super) const ICON_CLOCK: &str = "M12 3a9 9 0 1 0 0 18 9 9 0 1 0 0-18z M12 7v5l3 2";

/// The title, a one-line summary under it, and the tools on the right.
pub(super) fn head(title: &str, summary: Option<Markup>, tools: Markup) -> Markup {
    html! {
        div.page-head {
            div.page-title {
                h1 { (title) }
                @if let Some(summary) = summary { p.meta { (summary) } }
            }
            div.page-tools { (tools) }
        }
    }
}

/// "3 rules", "1 rule".
pub(super) fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The text filter of a list page. Rows carry `data-filter` with their words.
pub(super) fn filter(placeholder: &str, label: &str) -> Markup {
    html! {
        div.input-group {
            span data-align="inline-start" { (shell::icon(ICON_SEARCH)) }
            input.list-filter type="search" placeholder=(placeholder) aria-label=(label)
                autocomplete="off";
        }
    }
}

/// One tickable line of a rules menu: the row attribute it matches, the value, and what it shows.
pub(super) type RuleItem<'a> = (&'a str, String, Markup);

/// A tickable menu of rules next to the filter. `groups` are headed lists of
/// lines; ticks in one group widen the match, ticks in different groups
/// narrow it.
pub(super) fn rules_menu(id: &str, title: &str, groups: &[(&str, Vec<RuleItem<'_>>)]) -> Markup {
    html! {
        div.dropdown-menu {
            button.btn data-variant="outline" type="button" id={ (id) "-trigger" } aria-haspopup="menu"
                aria-controls={ (id) "-menu" } aria-expanded="false" {
                (shell::icon(ICON_FILTER))
                (title)
                span.badge.filter-count data-variant="secondary" hidden { "0" }
            }
            div id={ (id) "-popover" } data-popover aria-hidden="true" data-align="end" {
                div.rules-menu role="menu" id={ (id) "-menu" } aria-labelledby={ (id) "-trigger" } {
                    @for (n, (heading, items)) in groups.iter().enumerate() {
                        @if n > 0 { hr role="separator"; }
                        div role="group" aria-labelledby={ (id) "-g" (n) } {
                            div role="heading" id={ (id) "-g" (n) } { (heading) }
                            @for (rule, value, body) in items {
                                div role="menuitemcheckbox" aria-checked="false" data-rule=(rule) data-value=(value) {
                                    (body)
                                }
                            }
                        }
                    }
                    hr role="separator";
                    button role="menuitem" type="button" data-action="clear-list-filter" {
                        (shell::icon(ICON_CLOSE)) "Clear filters"
                    }
                }
            }
        }
    }
}

/// The coloured square at the start of a card or row; `hue` is 0 to 5, any
/// other value is grey.
pub(super) fn tile(hue: usize, icon: &str) -> Markup {
    html! {
        span.project-tile data-hue=(hue) aria-hidden="true" { (shell::icon(icon)) }
    }
}

/// One of six colours from a number, so a thing keeps its colour.
pub(super) fn hue(n: i64) -> usize {
    usize::try_from(n.rem_euclid(6)).unwrap_or(0)
}

/// The dashed row at the end of a list that opens the dialog `dialog`.
pub(super) fn new_row(dialog: &str, title: &str, about: &str) -> Markup {
    html! {
        button.item.new-row type="button" data-action="open-dialog" data-dialog=(dialog) aria-controls=(dialog) {
            figure { span.project-tile aria-hidden="true" { (shell::icon(ICON_PLUS)) } }
            section {
                h2 { (title) }
                p { (about) }
            }
        }
    }
}

/// The same as a dashed card at the end of a grid.
pub(super) fn new_card(dialog: &str, title: &str, about: &str) -> Markup {
    html! {
        button.new-card type="button" data-action="open-dialog" data-dialog=(dialog) aria-controls=(dialog) {
            span.project-tile { (shell::icon(ICON_PLUS)) }
            span.new-card-name { (title) }
            span.meta { (about) }
        }
    }
}

/// The "more" button of a row and its menu.
pub(super) fn menu(id: &str, label: &str, items: Markup) -> Markup {
    html! {
        div.card-action.dropdown-menu {
            button.btn data-variant="ghost" data-size="icon-sm" type="button" id={ (id) "-trigger" }
                aria-haspopup="menu" aria-controls=(id) aria-expanded="false" {
                (shell::icon(ICON_MORE))
                span.sr-only { (label) ": more" }
            }
            div id={ (id) "-popover" } data-popover aria-hidden="true" data-align="end" {
                div role="menu" id=(id) aria-labelledby={ (id) "-trigger" } { (items) }
            }
        }
    }
}

/// Shown by the script when the filter leaves nothing.
pub(super) fn none_found(what: &str, hint: &str) -> Markup {
    html! {
        div.empty.list-none hidden {
            header {
                figure { (shell::icon(ICON_SEARCH)) }
                h2 { "No " (what) " matches the filter" }
                p { (hint) }
            }
            section {
                button.btn data-variant="outline" type="button" data-action="clear-list-filter" {
                    "Clear the filter"
                }
            }
        }
    }
}

/// The library's dialog around a form whose inside is [`dialog_parts`]. The
/// form is the caller's: a `data-form` for the script, or a `method` and
/// `action` for the server. `open` opens it as the page loads, to show a
/// refused form again.
pub(super) fn dialog(id: &str, open: bool, form: Markup) -> Markup {
    html! {
        dialog.dialog id=(id) aria-labelledby={ (id) "-title" } aria-describedby={ (id) "-about" }
            data-open-on-load[open] {
            (form)
        }
    }
}

/// The header and the close button every dialog has, around `inner`.
pub(super) fn dialog_parts(id: &str, title: &str, about: &str, inner: Markup) -> Markup {
    html! {
        header {
            h2 id={ (id) "-title" } { (title) }
            p id={ (id) "-about" } { (about) }
        }
        (inner)
        button type="button" data-action="close-dialog" aria-label="Close" {
            (shell::icon(ICON_CLOSE))
        }
    }
}

/// The Cancel button of a dialog's footer.
pub(super) fn cancel() -> Markup {
    html! {
        button.btn data-variant="outline" type="button" data-action="close-dialog" { "Cancel" }
    }
}

/// A small window to look at something without leaving the page, which is
/// blurred behind it.
pub(super) fn glance(id: &str, title: &str, about: &str, inner: Markup) -> Markup {
    html! {
        dialog.dialog.glance id=(id) aria-labelledby={ (id) "-title" } aria-describedby={ (id) "-about" } {
            div { (dialog_parts(id, title, about, inner)) }
        }
    }
}
