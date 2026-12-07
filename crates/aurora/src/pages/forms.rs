//! Pieces every server-rendered form shares: the message after a save or a
//! refusal (one style, one place: the top of the page), the error summary,
//! the error under a field and the required/optional marker.

use maud::{Markup, html};

/// One refused field: the id of its input and what is wrong.
pub struct FieldError<'a> {
    pub id: &'a str,
    pub label: &'a str,
    pub message: &'a str,
}

/// The message at the top of a page: what was saved, or why a change was
/// refused. A refusal that names a field gets the summary instead.
pub fn flash(notice: Option<&str>, error: Option<&str>) -> Markup {
    html! {
        @if let Some(text) = notice {
            div.alert.flash.saved role="status" { section { (text) } }
        }
        @if let Some(text) = error {
            div.alert.flash.error data-variant="destructive" role="alert" { section { (text) } }
        }
    }
}

/// The library's empty box with one sentence in it (a link may be part of it).
pub fn empty_box(text: Markup) -> Markup {
    html! { div.empty { header { p { (text) } } } }
}

/// The list of problems at the top of a long form; each links to its field.
pub fn error_summary(errors: &[FieldError<'_>]) -> Markup {
    html! {
        @if !errors.is_empty() {
            section.error-summary role="alert" aria-labelledby="error-summary-h" {
                h2 #error-summary-h { "Nothing was saved" }
                ul {
                    @for error in errors {
                        li { a href={ "#" (error.id) } { (error.label) ": " (error.message) } }
                    }
                }
            }
        }
    }
}

/// The text under a field, tied to it by `aria-describedby="<id>-error"`.
pub fn field_error(id: &str, message: Option<&str>) -> Markup {
    html! {
        @if let Some(message) = message {
            p.field-error.form-error id={ (id) "-error" } { (message) }
        }
    }
}

/// `Name (required)` or `Note (optional)`: words, not an asterisk.
pub fn label_text(text: &str, required: bool) -> Markup {
    html! {
        (text) " "
        @if required { span.req { "(required)" } } @else { span.opt { "(optional)" } }
    }
}

/// The field a refusal is about, found by the word it uses for it; `None`
/// when the message names none of them (it then stays a message for the form).
pub fn field_of<'a>(message: &str, fields: &[(&'a str, &str)]) -> Option<&'a str> {
    let lower = message.to_lowercase();
    fields
        .iter()
        .filter_map(|(field, word)| lower.find(word).map(|at| (at, *field)))
        .min_by_key(|(at, _)| *at)
        .map(|(_, field)| field)
}

#[cfg(test)]
mod tests {
    use super::field_of;

    #[test]
    fn finds_the_first_field_a_message_names() {
        let fields = [("name", "name"), ("url", "url"), ("kinds", "kind")];
        assert_eq!(
            field_of("The URL must start with https://", &fields),
            Some("url")
        );
        assert_eq!(field_of("name is too long", &fields), Some("name"));
        assert_eq!(field_of("something else", &fields), None);
    }
}
