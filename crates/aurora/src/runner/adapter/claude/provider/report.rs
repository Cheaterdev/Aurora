//! What an agent's final output says about needing a person: the line it was
//! told to end with, and the actions it reports it was refused.
//!
//! * The marker: when the last non-empty line of the final answer starts with
//!   [`MARKER`], the rest of that line is the agent's question. Ready answers
//!   may follow it, one per line. The final answer is the `result` text of a
//!   `{"type":"result"}` line when the agent streams JSON, and otherwise the
//!   standard output itself.
//! * Refused actions: the `permission_denials` list of a Claude result line
//!   (`[{"tool_name":"Bash","tool_input":{"command":"..."}}]`). Only the tool
//!   and a short target are kept: the program of a command, the file name of a
//!   path, the host of an address; never arguments or contents.

use aurora_store::asked::{Asking, Choices};
use aurora_store::outcome::{MAX_REFUSED, MAX_REFUSED_CHARS, Refused, Statement};
use aurora_store::workflow_marks::ItemMark;
use aurora_store::workflow_plan::PlanVerdict;
use serde_json::{Map, Value};

pub use aurora_store::asked::MARKER;

/// Longer than the store's cap, which cuts it for good.
const MAX_QUESTION_BYTES: usize = 2000;

/// The question an answer ends with, and its ready answers.
pub fn asked_by(asking: &Asking) -> (Option<String>, Choices) {
    let question = asking.question().map(|question| {
        let mut end = question.len().min(MAX_QUESTION_BYTES);
        while !question.is_char_boundary(end) {
            end -= 1;
        }
        question[..end].to_string()
    });
    (question, asking.choices().unwrap_or_default())
}

/// What a result line says: the question its text ends with, and what was
/// refused.
#[derive(Debug, PartialEq, Eq)]
pub struct FinalReport {
    pub question: Option<String>,
    pub choices: Choices,
    pub refused: Vec<Refused>,
    /// What the last line says about a workflow's plan.
    pub verdict: Option<PlanVerdict>,
    /// What the last lines say about the items of a batch.
    pub items: Vec<ItemMark>,
    /// Whether the agent says it finished the task.
    pub statement: Statement,
}

pub fn claude_final(object: &Map<String, Value>) -> Option<FinalReport> {
    if object.get("type").and_then(Value::as_str) != Some("result") {
        return None;
    }
    let text = object.get("result").and_then(Value::as_str);
    // A statement of the result may follow the question or the verdict.
    let last = text.and_then(|text| {
        text.lines()
            .rev()
            .find(|line| !line.trim().is_empty() && Statement::in_line(line).is_none())
    });
    let statement = text
        .and_then(Statement::at_end)
        .unwrap_or(Statement::Silent);
    let items = text.map(ItemMark::at_end).unwrap_or_default();
    let mut asking = Asking::default();
    for line in text.unwrap_or_default().lines() {
        asking.follow(line);
    }
    let (question, choices) = asked_by(&asking);
    let verdict = last.and_then(PlanVerdict::in_line);
    let refused = object
        .get("permission_denials")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(denial).take(MAX_REFUSED).collect())
        .unwrap_or_default();
    Some(FinalReport {
        question,
        choices,
        refused,
        verdict,
        items,
        statement,
    })
}

fn short(text: &str) -> String {
    text.chars().take(MAX_REFUSED_CHARS).collect()
}

fn denial(entry: &Value) -> Option<Refused> {
    let tool = entry.get("tool_name").and_then(Value::as_str)?;
    let input = entry.get("tool_input");
    let text = |name: &str| input.and_then(|i| i.get(name)).and_then(Value::as_str);
    let file_name = |path: &str| path.rsplit(['/', '\\']).next().unwrap_or("").to_string();
    let target = if let Some(command) = text("command") {
        // A leading `NAME=value` may carry a secret.
        command
            .split_whitespace()
            .find(|word| !word.contains('='))
            .map(file_name)
    } else if let Some(path) = text("file_path").or_else(|| text("notebook_path")) {
        Some(file_name(path))
    } else {
        text("url").and_then(|url| {
            let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
            let authority = rest.split(['/', '?', '#']).next()?;
            Some(authority.rsplit('@').next()?.to_string())
        })
    };
    Some(Refused {
        tool: short(tool),
        target: short(&target.unwrap_or_default()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(line: &str) -> Option<FinalReport> {
        match serde_json::from_str::<Value>(line).unwrap() {
            Value::Object(object) => claude_final(&object),
            _ => None,
        }
    }

    #[test]
    fn the_marker_needs_a_sentence_at_the_start_of_the_line() {
        let question = |line: &str| {
            let mut asking = Asking::default();
            asking.follow(line);
            asked_by(&asking).0
        };
        assert_eq!(
            question("  NEEDS_PERSON: which database? "),
            Some("which database?".to_string())
        );
        assert_eq!(question("NEEDS_PERSON:"), None);
        assert_eq!(question("end with `NEEDS_PERSON: <sentence>`"), None);
    }

    #[test]
    fn ready_answers_follow_the_question() {
        let line = serde_json::json!({"type": "result",
            "result": "Done.\nNEEDS_PERSON: Which?\n- [ ] A\n- [ ] B\nNOT_FINISHED: no choice"});
        let found = report(&line.to_string()).unwrap();
        assert_eq!(found.question.as_deref(), Some("Which?"));
        assert_eq!(found.choices.suggestions, ["A", "B"]);
        assert!(found.choices.multiple);
    }

    #[test]
    fn only_the_last_line_of_the_result_text_asks() {
        let asks = report(r#"{"type":"result","result":"Done.\nNEEDS_PERSON: A or B?\n"}"#);
        assert_eq!(asks.unwrap().question.as_deref(), Some("A or B?"));
        let quotes = report(r#"{"type":"result","result":"NEEDS_PERSON: x\nNot needed."}"#);
        assert_eq!(quotes.unwrap().question, None);
        assert_eq!(report(r#"{"type":"assistant"}"#), None);
    }

    #[test]
    fn the_result_text_states_whether_the_task_is_finished() {
        let said = |text: &str| {
            let line = serde_json::json!({"type": "result", "result": text}).to_string();
            report(&line).unwrap()
        };
        assert_eq!(said("Done.\nFINISHED\n").statement, Statement::Finished);
        assert_eq!(
            said("NOT_FINISHED: the file cannot be written").statement,
            Statement::NotFinished("the file cannot be written".into())
        );
        assert_eq!(said("I have FINISHED it.").statement, Statement::Silent);
        assert_eq!(
            said("FINISHED\nOne more note.").statement,
            Statement::Silent
        );
        for text in ["PLAN_OK\nFINISHED", "FINISHED\nPLAN_OK"] {
            let found = said(text);
            assert_eq!(found.statement, Statement::Finished, "{text}");
            assert_eq!(found.verdict, Some(PlanVerdict::Ok), "{text}");
        }
        let marks = said("ITEM 1: DONE\nFINISHED");
        assert_eq!(marks.items.len(), 1);
        assert_eq!(marks.statement, Statement::Finished);
    }

    #[test]
    fn refused_actions_keep_only_a_short_target() {
        let line = r#"{"type":"result","permission_denials":[
            {"tool_name":"Bash","tool_input":{"command":"TOKEN=abc /usr/bin/curl -H secret"}},
            {"tool_name":"Write","tool_input":{"file_path":"C:\\private\\notes.txt","content":"s"}},
            {"tool_name":"WebFetch","tool_input":{"url":"https://u:pw@example.com/x?key=1"}},
            {"tool_name":"Task"},{"nothing":1}]}"#;
        let found = report(&line.replace('\n', " ")).unwrap().refused;
        let said: Vec<_> = found
            .iter()
            .map(|r| (r.tool.as_str(), r.target.as_str()))
            .collect();
        assert_eq!(
            said,
            [
                ("Bash", "curl"),
                ("Write", "notes.txt"),
                ("WebFetch", "example.com"),
                ("Task", "")
            ]
        );
    }

    #[test]
    fn a_long_list_is_cut() {
        let entry = r#"{"tool_name":"Bash"}"#;
        let line = format!(
            r#"{{"type":"result","permission_denials":[{}]}}"#,
            vec![entry; 40].join(",")
        );
        assert_eq!(report(&line).unwrap().refused.len(), MAX_REFUSED);
    }
}
