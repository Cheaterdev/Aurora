//! A team's open question on its card, and how the text of a comment is shown:
//! without the lines Aurora read as marks, and with the question an answer
//! quotes set apart.

use std::borrow::Cow;

use aurora_store::asked::Open;
use aurora_store::comments::Comment;
use aurora_store::marks::{self, Badge, Shown};
use maud::{Markup, html};

use super::{listing, shell};

/// The block on the card. The holder is always there, so a refresh of the card
/// can put a new question in or take an answered one out.
pub(super) fn block(open: Option<&Open>) -> Markup {
    html! {
        div #card-question {
            @if let Some(open) = open {
                div.alert.question-block role="group" aria-labelledby="card-question-title" {
                    (shell::icon(listing::ICON_QUESTION))
                    h2 #card-question-title { (open.team) " asks" }
                    section {
                        p.question-text { (open.question) }
                        @if open.multiple {
                            // One form: what is ticked and typed goes together.
                            form data-form="answer-question" data-run=(open.run_id) {
                                (ticks(&open.suggestions))
                                div.row {
                                    label.sr-only for="card-answer" { "Your own answer" }
                                    input.input #card-answer name="answer" maxlength="20000"
                                        autocomplete="off" placeholder="Add your own answer\u{2026}";
                                    button.btn type="submit" data-size="sm" data-variant="primary" {
                                        "Send"
                                    }
                                }
                                p.field-msg role="alert" {}
                            }
                        } @else if !open.suggestions.is_empty() {
                            form data-form="answer-question" data-run=(open.run_id) {
                                div.row {
                                    @for (at, suggestion) in open.suggestions.iter().enumerate() {
                                        button.btn type="submit" name="answer" value=(suggestion)
                                            data-variant=(if at == 0 { "primary" } else { "outline" })
                                            data-size="sm" { (suggestion) }
                                    }
                                }
                                p.field-msg role="alert" {}
                            }
                        }
                        // A form of its own, so Enter in the field sends what
                        // is typed and not the first suggestion.
                        @if !open.multiple {
                            form data-form="answer-question" data-run=(open.run_id) {
                                div.row {
                                    label.sr-only for="card-answer" { "Your answer" }
                                    input.input #card-answer name="answer" required
                                        maxlength="20000" autocomplete="off"
                                        placeholder="Type another answer\u{2026}";
                                    button.btn type="submit" data-size="sm"
                                        data-variant=(if open.suggestions.is_empty() { "primary" } else { "outline" }) {
                                        "Send"
                                    }
                                }
                                p.field-msg role="alert" {}
                            }
                        }
                        form.question-dismiss data-form="dismiss-question" data-run=(open.run_id) {
                            button.btn type="submit" data-variant="ghost" data-size="sm" {
                                "Dismiss" span.sr-only { " the question" }
                            }
                            p.field-msg role="alert" {}
                        }
                    }
                }
            }
        }
    }
}

/// The ready answers of a question that allows several, each a tick box.
pub(super) fn ticks(suggestions: &[String]) -> Markup {
    html! {
        fieldset.fieldset.checks.question-choices {
            legend { "Tick any that apply" }
            @for (at, suggestion) in suggestions.iter().enumerate() {
                label.check {
                    input.input type="checkbox" name={ "choice" (at) } value=(suggestion);
                    span { (suggestion) }
                }
            }
        }
    }
}

/// A comment's body as shown: the quoted lines it starts with, if any, the
/// rest, and what its hidden marks say.
pub(super) fn parts(comment: &Comment) -> (Option<String>, Cow<'_, str>, Vec<Badge>) {
    let Shown { text, badges } = if comment.author.kind == "human" {
        Shown {
            text: Cow::Borrowed(comment.body.as_str()),
            badges: Vec::new(),
        }
    } else {
        marks::in_message(&comment.body)
    };
    if !text.starts_with("> ") {
        return (None, text, badges);
    }
    let mut quote = Vec::new();
    let mut lines = text.split('\n').peekable();
    while let Some(line) = lines.next_if(|line| line.starts_with('>')) {
        quote.push(line.trim_start_matches('>').trim());
    }
    let rest = lines.collect::<Vec<_>>().join("\n").trim().to_string();
    (Some(quote.join("\n")), Cow::Owned(rest), badges)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(suggestions: &[&str]) -> Open {
        Open {
            run_id: 7,
            team: "bot".into(),
            question: "Blue or <red>?".into(),
            suggestions: suggestions.iter().map(|s| s.to_string()).collect(),
            multiple: false,
            refused: 0,
        }
    }

    #[test]
    fn several_answers_are_tick_boxes_in_one_form() {
        let mut open = open(&["Blue", "Red"]);
        open.multiple = true;
        let html = block(Some(&open)).into_string();
        assert_eq!(html.matches(r#"type="checkbox""#).count(), 2, "{html}");
        assert!(html.contains(r#"<label class="check">"#), "{html}");
        assert_eq!(html.matches(r#"data-form="answer-question""#).count(), 1);
        assert_eq!(html.matches(r#"data-variant="primary""#).count(), 1);
        assert!(!html.contains("required"), "{html}");
    }

    #[test]
    fn the_first_suggestion_is_the_primary_button() {
        let html = block(Some(&open(&["Blue", "Red"]))).into_string();
        assert!(html.contains("Blue or &lt;red&gt;?"));
        assert!(html.contains(r#"value="Blue" data-variant="primary""#));
        assert!(html.contains(r#"value="Red" data-variant="outline""#));
        assert!(html.contains(r#"data-form="dismiss-question" data-run="7""#));
        assert_eq!(html.matches(r#"data-variant="primary""#).count(), 1);
    }

    #[test]
    fn without_a_question_only_the_holder_is_left() {
        assert_eq!(
            block(None).into_string(),
            r#"<div id="card-question"></div>"#
        );
    }
}
