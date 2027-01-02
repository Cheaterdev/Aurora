//! An agent's text as it is **shown**: without the lines Aurora reads as marks,
//! with what they say kept as badges. The stored text is never changed.
//!
//! A line is hidden only where Aurora would read it, so the same words quoted
//! in ordinary text stay.

use std::borrow::Cow;

use crate::asked;
use crate::outcome::Statement;
use crate::questions::proposal_line;
use crate::workflow_marks::ItemMark;
use crate::workflow_plan::PlanVerdict;

/// What a hidden line says that the reader still needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Badge {
    Finished,
    NotFinished(String),
    PlanOk,
    NeedsReplan(String),
    Item(ItemMark),
    Proposal(String),
}

impl Badge {
    pub fn label(&self) -> String {
        match self {
            Badge::Finished => "Finished".into(),
            Badge::NotFinished(_) => "Not finished".into(),
            Badge::PlanOk => "Plan is sound".into(),
            Badge::NeedsReplan(_) => "Needs replanning".into(),
            Badge::Item(mark) if mark.failed => format!("Item {} failed", mark.item),
            Badge::Item(mark) => format!("Item {} done", mark.item),
            Badge::Proposal(_) => "Proposal".into(),
        }
    }

    /// The words beside the label; may be empty.
    pub fn note(&self) -> &str {
        match self {
            Badge::NotFinished(why) | Badge::NeedsReplan(why) | Badge::Proposal(why) => why,
            Badge::Item(mark) => &mark.reason,
            Badge::Finished | Badge::PlanOk => "",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Shown<'a> {
    pub text: Cow<'a, str>,
    pub badges: Vec<Badge>,
}

/// A comment or a chat message. Proposal lines stay: the ones Aurora read were
/// replaced before the text was stored.
pub fn in_message(text: &str) -> Shown<'_> {
    shown(text, false)
}

/// An agent's words in a run's session, which keeps them as they were said.
pub fn in_run(text: &str) -> Shown<'_> {
    shown(text, true)
}

fn shown(text: &str, proposals: bool) -> Shown<'_> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut hidden: Vec<(usize, Option<Badge>)> = Vec::new();
    let mut question = None;
    // From the end, as far as the marks an answer ends with reach.
    let (mut stated, mut last, mut items) = (false, true, true);
    for (at, line) in lines.iter().enumerate().rev() {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(statement) = Statement::in_line(line) {
            // Only the last statement counts.
            let badge = (!stated).then_some(match statement {
                Statement::NotFinished(why) => Badge::NotFinished(why),
                _ => Badge::Finished,
            });
            hidden.push((at, badge));
            stated = true;
            continue;
        }
        let verdict = PlanVerdict::in_line(line);
        let item = ItemMark::in_line(line);
        if last {
            match &verdict {
                Some(PlanVerdict::Ok) => hidden.push((at, Some(Badge::PlanOk))),
                Some(PlanVerdict::NeedsReplan(why)) => {
                    hidden.push((at, Some(Badge::NeedsReplan(why.clone()))));
                }
                None => {
                    // Answers that are not offered stay as written, and the
                    // question with them.
                    if let Some((from, asking)) = asked::ending(&lines[..=at])
                        && asking.choices().is_some()
                    {
                        question = lines[from]
                            .trim()
                            .strip_prefix(asked::MARKER)
                            .map(str::trim);
                        hidden.extend((from..=at).map(|line| (line, None)));
                    }
                }
            }
            last = false;
        }
        match &item {
            Some(mark) if items => hidden.push((at, Some(Badge::Item(mark.clone())))),
            _ => items = false,
        }
        if verdict.is_none() && item.is_none() {
            break;
        }
    }
    if proposals {
        for (at, line) in lines.iter().enumerate() {
            if let Some(proposed) = proposal_line(line) {
                hidden.push((at, Some(Badge::Proposal(proposed.to_string()))));
            }
        }
    }
    if hidden.is_empty() {
        return Shown {
            text: Cow::Borrowed(text),
            badges: Vec::new(),
        };
    }
    hidden.sort_by_key(|(at, _)| *at);
    let kept = lines
        .iter()
        .enumerate()
        .filter(|(at, _)| hidden.binary_search_by_key(at, |(at, _)| *at).is_err())
        .map(|(_, line)| *line)
        .collect::<Vec<_>>()
        .join("\n");
    let kept = kept.trim_end();
    // A text that only asks shows the question itself.
    let text = match question {
        Some(question) if kept.trim().is_empty() => question,
        _ => kept,
    };
    Shown {
        text: Cow::Owned(text.to_string()),
        badges: hidden.into_iter().filter_map(|(_, badge)| badge).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(text: &str) -> (String, Vec<(String, String)>) {
        let shown = in_run(text);
        let badges = shown
            .badges
            .iter()
            .map(|b| (b.label(), b.note().to_string()))
            .collect();
        (shown.text.into_owned(), badges)
    }

    fn badge(label: &str, note: &str) -> (String, String) {
        (label.into(), note.into())
    }

    #[test]
    fn each_mark_is_hidden_and_says_what_the_reader_needs() {
        for (line, label, note) in [
            ("FINISHED", "Finished", ""),
            ("NOT_FINISHED: no disk", "Not finished", "no disk"),
            ("PLAN_OK", "Plan is sound", ""),
            (
                "NEEDS_REPLAN: a card is gone",
                "Needs replanning",
                "a card is gone",
            ),
            ("ITEM 1: DONE", "Item 1 done", ""),
            ("ITEM 2: FAILED no test", "Item 2 failed", "no test"),
            (
                "PROPOSE: Cover it | No test. | It fails.",
                "Proposal",
                "Cover it | No test. | It fails.",
            ),
        ] {
            assert_eq!(
                said(&format!("Done.\n\n{line}\n")),
                ("Done.".into(), vec![badge(label, note)]),
                "{line}"
            );
        }
    }

    #[test]
    fn marks_that_end_an_answer_together_are_all_hidden() {
        assert_eq!(
            said("Checked.\nITEM 1: DONE\nITEM 2: FAILED late\nFINISHED"),
            (
                "Checked.".into(),
                vec![
                    badge("Item 1 done", ""),
                    badge("Item 2 failed", "late"),
                    badge("Finished", "")
                ]
            )
        );
        assert_eq!(
            said("FINISHED\nPLAN_OK"),
            (
                String::new(),
                vec![badge("Finished", ""), badge("Plan is sound", "")]
            )
        );
    }

    #[test]
    fn the_line_read_as_a_question_is_not_shown() {
        assert_eq!(
            said("Done.\nNEEDS_PERSON: A or B?\n"),
            ("Done.".into(), vec![])
        );
        assert_eq!(
            said("Done.\nNEEDS_PERSON: A?\nNOT_FINISHED: no choice"),
            ("Done.".into(), vec![badge("Not finished", "no choice")])
        );
        assert_eq!(said("NEEDS_PERSON: A or B?"), ("A or B?".into(), vec![]));
    }

    #[test]
    fn the_ready_answers_are_hidden_with_the_question() {
        for asks in [
            "NEEDS_PERSON: A or B?\n- A\n- B\n",
            "NEEDS_PERSON: A or B?\n\n- [ ] A\n- [ ] B\nNOT_FINISHED: no choice",
        ] {
            assert_eq!(in_run(&format!("Done.\n{asks}")).text, "Done.", "{asks}");
            assert_eq!(in_message(asks).text, "A or B?", "{asks}");
        }
    }

    #[test]
    fn a_quoted_word_stays() {
        for kept in [
            "end with `NEEDS_PERSON: <sentence>`",
            "NEEDS_PERSON: x\nNot needed.",
            "NEEDS_PERSON:",
            "NEEDS_PERSON: x\n- y\nNot needed.",
            "NEEDS_PERSON: x\n- 1\n- 2\n- 3\n- 4",
            "- a list\n- of my own",
            "I have FINISHED it.",
            "FINISHED\nOne more note.",
            "> NOT_FINISHED: why",
            "`PLAN_OK`",
            "NEEDS_REPLAN: x\nThat was yesterday.",
            "NEEDS_REPLAN:",
            "ITEM 1: DONE\nThat is all.",
            "ITEM 1: DONE, mostly",
            "Write `PROPOSE: title | why | test`.",
            "TOOL {\"tool\":\"retry_card\"} starts it again",
            "",
        ] {
            assert_eq!(
                in_run(kept),
                Shown {
                    text: Cow::Borrowed(kept),
                    badges: vec![]
                },
                "{kept}"
            );
        }
    }

    #[test]
    fn a_proposal_in_a_message_was_not_read_and_stays() {
        let text = "PROPOSE: Cover it | No test. | It fails.";
        assert_eq!(in_message(text).text, text);
    }
}
