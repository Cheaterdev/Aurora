//! A window over the page: its sections at the left, the picked one at the
//! right. All of it is part of the page; `assets/app.js` shows the sections,
//! asks before typed text is lost and keeps the open section in the address,
//! as `#<window>/<section>`. The project settings window is drawn section by
//! section instead (`project_settings_view.rs`) and shares the look.

use maud::{Markup, html};

use super::project_settings_view::{ICON_BACK, ICON_CHEVRON, head_text};
use super::{listing, shell};

/// One line of the list of sections.
pub(super) struct Entry<'a> {
    pub section: &'a str,
    pub title: &'a str,
    pub icon: &'a str,
    pub count: Option<usize>,
}

impl<'a> Entry<'a> {
    pub fn new(section: &'a str, title: &'a str, icon: &'a str) -> Self {
        Self {
            section,
            title,
            icon,
            count: None,
        }
    }

    pub fn counting(self, count: usize) -> Self {
        Self {
            count: Some(count),
            ..self
        }
    }
}

/// The head of the list: what the window is about.
pub(super) fn about(mark: Markup, name: &str, line: Markup) -> Markup {
    html! {
        div.window-about {
            (mark)
            div {
                strong { (name) }
                span.meta { (line) }
            }
        }
    }
}

/// A group of the list. `shown` is the section the window opens with.
pub(super) fn group(title: &str, entries: &[Entry<'_>], shown: &str) -> Markup {
    html! {
        div.window-group {
            p { (title) }
            @for entry in entries {
                (line(entry.section, shown, html! {
                    (shell::icon(entry.icon))
                    span { (entry.title) }
                    @if let Some(count) = entry.count {
                        span.meta data-count-of=(entry.section) hidden[count == 0] { (count) }
                    }
                }))
            }
        }
    }
}

/// A line of the list with an inside of its own.
pub(super) fn line(section: &str, shown: &str, inner: Markup) -> Markup {
    html! {
        button type="button" data-show=(section) aria-current=[(section == shown).then_some("page")] {
            (inner)
            (shell::icon(ICON_CHEVRON))
        }
    }
}

/// The way back to the list on a phone, where the list is a page of its own.
pub(super) fn to_list(list: &str) -> Markup {
    html! {
        button.window-back.phone-only type="button" data-action="window-list" {
            (shell::icon(ICON_BACK)) (list)
        }
    }
}

pub(super) struct Section<'a> {
    pub name: &'a str,
    pub title: &'a str,
    pub about: Markup,
    pub tools: Markup,
    /// What the list is called on a phone.
    pub list: &'a str,
}

/// A section that is part of the page.
pub(super) fn section(section: &Section<'_>, shown: &str, body: Markup) -> Markup {
    html! {
        section.window-section data-section=(section.name) aria-label=(section.title)
            hidden[section.name != shown] {
            (to_list(section.list))
            (head_text(section.title, html! { (section.about) }, html! { (section.tools) }))
            (body)
        }
    }
}

/// A section the script fetches from `address` when it is first shown.
pub(super) fn fetched(name: &str, title: &str, list: &str, address: &str, shown: &str) -> Markup {
    html! {
        section.window-section data-section=(name) aria-label=(title) data-src=(address)
            hidden[name != shown] {
            (to_list(list))
            div.window-section data-part { (head_text(title, html! { "Loading\u{2026}" }, html! {})) }
        }
    }
}

/// The same section, shown with what its address holds already in it.
pub(super) fn loaded(name: &str, title: &str, list: &str, address: &str, part: Markup) -> Markup {
    html! {
        section.window-section data-section=(name) aria-label=(title) data-src=(address) data-loaded {
            (to_list(list))
            (part)
        }
    }
}

pub(super) struct Window<'a> {
    pub id: &'a str,
    /// What the window is, for who cannot see it.
    pub label: &'a str,
    /// `small` or `large`; without it the size of the project settings.
    pub size: Option<&'a str>,
    /// Shows it as the page loads, after the server refused what it sent.
    pub open: bool,
    pub about: Markup,
    pub list: Markup,
    pub sections: Markup,
    /// The form the bar at the foot saves; a window without one has no bar.
    pub form: Option<&'a str>,
}

pub(super) fn window(window: &Window<'_>) -> Markup {
    html! {
        dialog.window data-sections id=(window.id) aria-label=(window.label) data-size=[window.size]
            data-open-on-load[window.open] {
            div.window-box {
                nav.window-nav aria-label="Sections" { (window.about) (window.list) }
                div.window-main {
                    div.window-body tabindex="-1" { (window.sections) }
                    @if let Some(form) = window.form {
                        div.window-bar {
                            p.field-msg data-message-for=(form) role="alert" {}
                            span.meta { "Not saved yet" }
                            button.btn type="button" data-variant="outline" data-action="window-discard" {
                                "Discard"
                            }
                            button.btn type="submit" form=(form) data-variant="primary" { "Save" }
                        }
                    }
                }
                (close_button())
            }
            @if window.form.is_some() { (leave_dialog(&format!("{}-leave", window.id), "window-leave")) }
        }
    }
}

pub(super) fn close_button() -> Markup {
    html! {
        button.btn.window-close type="button" data-variant="ghost" data-size="icon-sm"
            data-action="close-window" title="Close" {
            (shell::icon(listing::ICON_CLOSE))
            span.sr-only { "Close" }
        }
    }
}

/// Asks before typed text is lost.
pub(super) fn leave_dialog(id: &str, action: &str) -> Markup {
    listing::dialog(
        id,
        false,
        html! {
            div {
                (listing::dialog_parts(id, "Leave without saving?", "What you changed here is not saved yet.", html! {
                    footer {
                        button.btn type="button" data-variant="outline" data-action="close-dialog" { "Keep editing" }
                        button.btn type="button" data-variant="primary" data-action=(action) { "Leave" }
                    }
                }))
            }
        },
    )
}
