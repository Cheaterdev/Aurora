//! What the answer of a batch run says about each of its items.

use serde::{Deserialize, Serialize};

use crate::workflows::MAX_BATCH_CAP;

/// One line of an answer: `ITEM <number>: DONE` or `ITEM <number>: FAILED <why>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemMark {
    /// The item's number in the run's first message.
    pub item: i64,
    pub failed: bool,
    /// Why it failed; empty when done or when nothing was said.
    pub reason: String,
}

impl ItemMark {
    pub fn in_line(line: &str) -> Option<ItemMark> {
        let (item, said) = line.trim().strip_prefix("ITEM ")?.split_once(':')?;
        let item = item.trim().parse().ok()?;
        let said = said.trim();
        if said == "DONE" {
            return Some(ItemMark {
                item,
                failed: false,
                reason: String::new(),
            });
        }
        let why = said.strip_prefix("FAILED")?;
        if why.starts_with(char::is_alphanumeric) {
            return None;
        }
        Some(ItemMark {
            item,
            failed: true,
            reason: why.trim_start_matches([' ', ':', '-']).to_string(),
        })
    }

    /// Takes the next line of an answer into `marks`, which so always holds the
    /// marks the text ends with: any other line that is not empty drops them.
    pub fn follow(marks: &mut Vec<ItemMark>, line: &str) {
        if line.trim().is_empty() || crate::outcome::Statement::in_line(line).is_some() {
            return;
        }
        match ItemMark::in_line(line) {
            Some(mark) => {
                if marks.len() as i64 >= MAX_BATCH_CAP {
                    marks.remove(0);
                }
                marks.push(mark);
            }
            None => marks.clear(),
        }
    }

    /// The marks in the last lines of `text`.
    pub fn at_end(text: &str) -> Vec<ItemMark> {
        let mut marks = Vec::new();
        for line in text.lines() {
            ItemMark::follow(&mut marks, line);
        }
        marks
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_marks_the_answer_ends_with_count() {
        let marks = ItemMark::at_end(
            "ITEM 9: DONE\nChecked all.\nITEM 1: DONE\n\n  ITEM 2: FAILED: no test\nITEM 3: FAILED\n",
        );
        let said: Vec<_> = marks
            .iter()
            .map(|m| (m.item, m.failed, m.reason.as_str()))
            .collect();
        assert_eq!(said, [(1, false, ""), (2, true, "no test"), (3, true, "")]);
        assert_eq!(ItemMark::at_end("ITEM 1: DONE\nThat is all."), []);
        for line in ["ITEM 1: DONE, mostly", "ITEM x: DONE", "ITEM 1: FAILEDX"] {
            assert_eq!(ItemMark::in_line(line), None, "{line}");
        }
    }
}
