//! What an agent says about its own cost, read from its standard output.
//!
//! An agent that streams JSON lines (Claude Code's `stream-json` is one)
//! reports usage in a line that is a JSON object with `"type": "result"` or a
//! top-level `total_cost_usd`:
//!
//! ```json
//! {"type":"result","total_cost_usd":0.0123,"duration_ms":4200,
//!  "usage":{"input_tokens":10,"output_tokens":20,
//!           "cache_creation_input_tokens":5,"cache_read_input_tokens":7}}
//! ```
//!
//! Every field is optional and the latest report wins (reports are running
//! totals, so a later one replaces an earlier one; nothing is ever added up).
//! Anything else on the output is ignored. A run whose agent reports nothing
//! has no usage, which is not the same as zero.

use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;

use aurora_store::asked::Asking;
use aurora_store::outcome::Statement;
use aurora_store::runs::{PlanStep, Progress, Usage};
use aurora_store::workflow_marks::ItemMark;
use aurora_store::workflow_plan::PlanVerdict;
use serde_json::Value;
use tokio::sync::watch;

use super::super::Adapter;
use super::limit;
use super::provider::Provider;
use super::provider::report::{self, FinalReport};

/// A longer line is not a report; it is skipped to its end.
const MAX_LINE: usize = 1 << 20;
/// A cost beyond this many dollars is not believed.
const MAX_COST_USD: f64 = 1_000_000_000.0;

/// Lines in, the latest report out.
#[derive(Default)]
pub struct Scanner {
    line: Vec<u8>,
    skipping: bool,
    latest: Usage,
    /// Also reads the session the agent reports, when its program has a
    /// provider (see [`super::provider`]).
    provider: Option<&'static Provider>,
    /// For a tool without an adapter: only the plain-text signals are read,
    /// never cost, tokens, progress or a JSON report.
    plain: bool,
    session: Option<String>,
    /// Lines read so far, and the latest one that reported a usage limit.
    lines: u64,
    limit: Option<(u64, limit::Seen)>,
    /// The question the lines so far end with, for an agent that prints
    /// plain text.
    asked: Asking,
    /// The verdict of the latest non-empty line on a workflow's plan.
    verdict: Option<PlanVerdict>,
    /// The batch item marks the lines so far end with.
    items: Vec<ItemMark>,
    /// The latest result line of an agent that streams JSON.
    last_report: Option<FinalReport>,
    /// The plan, changed lines and last action, from the tool calls of an
    /// agent that streams JSON.
    progress: Progress,
    files: BTreeSet<String>,
    /// File writes and edits by call id, counted once their result says
    /// they succeeded.
    pending: HashMap<String, crate::session::FileChange>,
    last_words: LastWords,
    /// What the plain output says about the task, for an agent with no result
    /// line.
    said: Option<Statement>,
}

/// The end of a session, as a `stream-json` agent reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LastWords {
    /// The text of the latest result line.
    pub text: Option<String>,
    /// That line said the session ended in an error.
    pub error: bool,
    /// The tokens of context the session held at its latest message. The
    /// result line's usage adds up every turn, so it is not this.
    pub context_tokens: Option<i64>,
}

/// File writes and edits waiting for their result; more are not counted.
const MAX_PENDING: usize = 256;

/// A usage-limit line only explains a run's end when it is among the last
/// lines the agent printed.
const LIMIT_TAIL_LINES: u64 = 30;

impl Scanner {
    pub fn latest(&self) -> Usage {
        self.latest
    }

    /// The latest session the agent reported.
    pub fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    /// Feeds output bytes; returns whether the latest report changed.
    pub fn feed(&mut self, bytes: &[u8]) -> bool {
        let before = self.latest;
        for piece in bytes.split_inclusive(|b| *b == b'\n') {
            let ends = piece.ends_with(b"\n");
            if !self.skipping {
                if self.line.len() + piece.len() > MAX_LINE {
                    self.line.clear();
                    self.skipping = true;
                } else {
                    self.line.extend_from_slice(piece);
                }
            }
            if ends {
                if !self.skipping {
                    let line = std::mem::take(&mut self.line);
                    self.read_line(&line);
                }
                self.line.clear();
                self.skipping = false;
            }
        }
        self.latest != before
    }

    /// Reads what is left when the stream ends without a final newline.
    pub fn finish(&mut self) {
        if !self.skipping && !self.line.is_empty() {
            let line = std::mem::take(&mut self.line);
            self.read_line(&line);
        }
    }

    /// The usage limit the agent reported near the end of its output, if any.
    fn limit_hit(&self) -> Option<limit::Seen> {
        self.limit
            .filter(|(at, _)| self.lines - at < LIMIT_TAIL_LINES)
            .map(|(_, seen)| seen)
    }

    fn read_line(&mut self, line: &[u8]) {
        let text = String::from_utf8_lossy(line);
        let text = text.trim();
        self.lines += 1;
        if let Some(seen) = limit::in_line(text) {
            self.limit = Some((self.lines, seen));
        }
        if let Some(provider) = self.provider
            && let Some(session) = provider.session_in_line(text)
        {
            self.session = Some(session);
        }
        self.asked.follow(text);
        // A statement of the result may follow the verdict.
        if !text.is_empty() && Statement::in_line(text).is_none() {
            self.verdict = PlanVerdict::in_line(text);
        }
        Statement::follow(&mut self.said, text);
        ItemMark::follow(&mut self.items, text);
        if self.plain {
            return;
        }
        if text.starts_with('{')
            && (text.contains("\"tool_use\"") || text.contains("\"tool_result\""))
        {
            self.follow_tools(text);
        }
        // Cheap test first: most lines are not reports.
        let may_report = ["usage", "cost", "result"]
            .iter()
            .any(|word| text.contains(word))
            || text.contains("permission_denials");
        if !text.starts_with('{') || !may_report {
            return;
        }
        let Ok(Value::Object(object)) = serde_json::from_str::<Value>(text) else {
            return;
        };
        if let Some(found) = report::claude_final(&object) {
            self.last_report = Some(found);
        }
        self.follow_end(&object);
        let is_result = object.get("type").and_then(Value::as_str) == Some("result");
        let cost = object
            .get("total_cost_usd")
            .or_else(|| is_result.then(|| object.get("cost_usd")).flatten())
            .and_then(Value::as_f64)
            .and_then(cost_micros);
        if !is_result && cost.is_none() {
            return;
        }
        let usage = object.get("usage").and_then(Value::as_object);
        let count = |name: &str| usage.and_then(|u| u.get(name)).and_then(Value::as_i64);
        let input = [
            "input_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ]
        .iter()
        .filter_map(|name| count(name))
        .reduce(i64::saturating_add);
        let reported = Usage {
            input_tokens: input,
            output_tokens: count("output_tokens"),
            cost_micros: cost,
            duration_ms: object.get("duration_ms").and_then(Value::as_i64),
        };
        // A later report may know less than an earlier one: keep what it left out.
        let merged = Usage {
            input_tokens: reported.input_tokens.or(self.latest.input_tokens),
            output_tokens: reported.output_tokens.or(self.latest.output_tokens),
            cost_micros: reported.cost_micros.or(self.latest.cost_micros),
            duration_ms: reported.duration_ms.or(self.latest.duration_ms),
        };
        self.latest = Usage {
            input_tokens: merged.input_tokens.filter(|v| *v >= 0),
            output_tokens: merged.output_tokens.filter(|v| *v >= 0),
            cost_micros: merged.cost_micros,
            duration_ms: merged.duration_ms.filter(|v| *v >= 0),
        };
    }
}

impl Scanner {
    pub fn progress(&self) -> &Progress {
        &self.progress
    }

    fn follow_end(&mut self, object: &serde_json::Map<String, Value>) {
        match object.get("type").and_then(Value::as_str) {
            // A sub-agent's messages have a context of their own.
            Some("assistant") if object.get("parent_tool_use_id").is_none_or(Value::is_null) => {
                let Some(usage) = object.get("message").and_then(|m| m.get("usage")) else {
                    return;
                };
                let held = [
                    "input_tokens",
                    "cache_creation_input_tokens",
                    "cache_read_input_tokens",
                    "output_tokens",
                ]
                .iter()
                .filter_map(|name| usage.get(*name).and_then(Value::as_i64))
                .filter(|count| *count >= 0)
                .reduce(i64::saturating_add);
                if held.is_some() {
                    self.last_words.context_tokens = held;
                }
            }
            Some("result") => {
                self.last_words.text = object
                    .get("result")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                self.last_words.error =
                    object.get("is_error").and_then(Value::as_bool) == Some(true);
            }
            _ => {}
        }
    }

    fn follow_tools(&mut self, text: &str) {
        let Ok(Value::Object(object)) = serde_json::from_str::<Value>(text) else {
            return;
        };
        let Some(blocks) = object
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
        else {
            return;
        };
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("tool_use") => {
                    let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                    let input = block.get("input");
                    if let Some(todos) = crate::session::todos(name, input) {
                        self.progress.plan = Some(
                            todos
                                .into_iter()
                                .map(|todo| PlanStep {
                                    text: todo.text,
                                    status: todo.status,
                                })
                                .collect(),
                        );
                        continue;
                    }
                    self.progress.activity = Some(crate::session_words::call_summary(name, input));
                    if let (Some(change), Some(id)) = (
                        crate::session::file_change(name, input),
                        block.get("id").and_then(Value::as_str),
                    ) && self.pending.len() < MAX_PENDING
                    {
                        self.pending.insert(id.to_string(), change);
                    }
                }
                Some("tool_result") => {
                    let Some(id) = block.get("tool_use_id").and_then(Value::as_str) else {
                        continue;
                    };
                    let failed = block.get("is_error").and_then(Value::as_bool) == Some(true);
                    if let Some(change) = self.pending.remove(id)
                        && !failed
                    {
                        let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
                        let p = &mut self.progress;
                        p.lines_added = p.lines_added.saturating_add(count(change.added));
                        p.lines_removed = p.lines_removed.saturating_add(count(change.removed));
                        self.files.insert(change.file);
                        p.files_edited = count(self.files.len());
                    }
                }
                _ => {}
            }
        }
    }
}

fn cost_micros(dollars: f64) -> Option<i64> {
    if dollars.is_finite() && (0.0..=MAX_COST_USD).contains(&dollars) {
        // In range by the test above.
        Some((dollars * 1_000_000.0).round() as i64)
    } else {
        None
    }
}

/// A [`Scanner`] shared by the reader task and the run's supervisor, which
/// also watches the running cost to enforce a budget.
pub struct Feed {
    scanner: Mutex<Scanner>,
    cost: watch::Sender<Option<i64>>,
    session: watch::Sender<Option<String>>,
    progress: watch::Sender<Progress>,
}

impl Feed {
    /// `adapter`: the agent tool's adapter, which says what of the output is
    /// read; none reads only plain-text signals.
    pub fn new(adapter: Option<&'static Adapter>) -> Feed {
        Feed {
            scanner: Mutex::new(Scanner {
                provider: adapter.and_then(|a| a.sessions),
                plain: adapter.is_none_or(|a| !a.reads_stream),
                ..Scanner::default()
            }),
            cost: watch::channel(None).0,
            session: watch::channel(None).0,
            progress: watch::channel(Progress::default()).0,
        }
    }

    pub fn push(&self, bytes: &[u8]) {
        let (changed, cost, session, progress) = {
            let mut scanner = self
                .scanner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                scanner.feed(bytes),
                scanner.latest().cost_micros,
                scanner.session().map(str::to_string),
                scanner.progress().clone(),
            )
        };
        self.progress.send_if_modified(|seen| {
            let differs = *seen != progress;
            if differs {
                *seen = progress;
            }
            differs
        });
        if changed {
            self.cost.send_replace(cost);
        }
        if session.is_some() {
            self.session.send_if_modified(|seen| {
                let differs = *seen != session;
                if differs {
                    *seen = session;
                }
                differs
            });
        }
    }

    /// The session reported so far, the last line included.
    pub fn session(&self) -> Option<String> {
        let mut scanner = self
            .scanner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        scanner.finish();
        scanner.session().map(str::to_string)
    }

    /// Drops what was read as the session: a start over has none until the
    /// agent reports one.
    pub fn forget_session(&self) {
        self.scanner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .session = None;
        self.session.send_replace(None);
    }

    /// Resolves with each session the agent reports, as it reports it; ends
    /// only with the feed.
    pub fn sessions(&self) -> watch::Receiver<Option<String>> {
        self.session.subscribe()
    }

    /// Resolves with each change of the run's progress.
    pub fn progress_changes(&self) -> watch::Receiver<Progress> {
        self.progress.subscribe()
    }

    /// The progress once the output has ended, the last line included.
    pub fn final_progress(&self) -> Progress {
        let mut scanner = self
            .scanner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        scanner.finish();
        scanner.progress().clone()
    }

    /// The final report: what is known once the output has ended.
    pub fn finish(&self) -> Option<Usage> {
        let mut scanner = self
            .scanner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        scanner.finish();
        let usage = scanner.latest();
        (!usage.is_empty()).then_some(usage)
    }

    /// What the session ended with, once the output has ended.
    pub fn last_words(&self) -> LastWords {
        let mut scanner = self
            .scanner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        scanner.finish();
        scanner.last_words.clone()
    }

    /// The usage limit the agent reported near the end of its output, once the
    /// output has ended.
    pub fn limit_hit(&self) -> Option<limit::Seen> {
        let mut scanner = self
            .scanner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        scanner.finish();
        scanner.limit_hit()
    }

    /// What the agent ended with, once the output has ended: the question it
    /// asks a person and the actions it was refused.
    pub fn final_report(&self) -> FinalReport {
        let mut scanner = self
            .scanner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        scanner.finish();
        match &scanner.last_report {
            Some(found) => FinalReport {
                question: found.question.clone(),
                choices: found.choices.clone(),
                refused: found.refused.clone(),
                verdict: found.verdict.clone(),
                items: found.items.clone(),
                statement: match &found.statement {
                    Statement::Silent => scanner.said.clone().unwrap_or(Statement::Silent),
                    stated => stated.clone(),
                },
            },
            None => {
                let (question, choices) = report::asked_by(&scanner.asked);
                FinalReport {
                    question,
                    choices,
                    refused: Vec::new(),
                    verdict: scanner.verdict.clone(),
                    items: scanner.items.clone(),
                    statement: scanner.said.clone().unwrap_or(Statement::Silent),
                }
            }
        }
    }

    /// The cost reported so far, in millionths of a dollar.
    pub fn cost(&self) -> Option<i64> {
        *self.cost.borrow()
    }

    /// Resolves with the reported cost once it is above `max`; never
    /// resolves when it never is.
    pub async fn cost_above(&self, max: i64) -> i64 {
        let mut seen = self.cost.subscribe();
        loop {
            if let Some(cost) = *seen.borrow_and_update()
                && cost > max
            {
                return cost;
            }
            if seen.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(text: &str) -> Usage {
        let mut scanner = Scanner::default();
        scanner.feed(text.as_bytes());
        scanner.finish();
        scanner.latest()
    }

    #[test]
    fn a_result_line_gives_tokens_cost_and_duration() {
        let usage = scan(
            "{\"type\":\"result\",\"total_cost_usd\":0.0123,\"duration_ms\":4200,\
             \"usage\":{\"input_tokens\":10,\"output_tokens\":20,\
             \"cache_creation_input_tokens\":5,\"cache_read_input_tokens\":7}}\n",
        );
        assert_eq!(
            usage,
            Usage {
                input_tokens: Some(22),
                output_tokens: Some(20),
                cost_micros: Some(12_300),
                duration_ms: Some(4200),
            }
        );
    }

    #[test]
    fn output_without_a_report_has_no_usage() {
        let usage = scan("hello\n{\"type\":\"assistant\",\"usage\":{\"output_tokens\":3}}\n{}\n");
        assert!(usage.is_empty(), "{usage:?}");
    }

    #[test]
    fn a_result_without_numbers_is_not_zero() {
        let usage = scan("{\"type\":\"result\",\"subtype\":\"success\"}\n");
        assert_eq!(usage, Usage::default());
    }

    #[test]
    fn the_latest_report_wins_and_is_not_added() {
        let usage = scan(
            "{\"total_cost_usd\":0.5}\n{\"total_cost_usd\":0.75,\"usage\":{\"output_tokens\":9}}\n\
             {\"type\":\"result\",\"total_cost_usd\":1.0}\n",
        );
        assert_eq!(usage.cost_micros, Some(1_000_000));
        assert_eq!(usage.output_tokens, Some(9));
    }

    #[test]
    fn lines_split_across_reads_and_a_last_line_without_newline_count() {
        let mut scanner = Scanner::default();
        assert!(!scanner.feed(b"{\"type\":\"result\",\"total_co"));
        assert!(scanner.feed(b"st_usd\":2}\n"));
        assert_eq!(scanner.latest().cost_micros, Some(2_000_000));
        let mut scanner = Scanner::default();
        scanner.feed(b"{\"total_cost_usd\":3}");
        assert!(scanner.latest().is_empty());
        scanner.finish();
        assert_eq!(scanner.latest().cost_micros, Some(3_000_000));
    }

    #[test]
    fn nonsense_numbers_are_not_believed() {
        assert!(scan("{\"total_cost_usd\":-1}\n").is_empty());
        assert!(scan("{\"total_cost_usd\":1e30}\n").is_empty());
        let usage = scan("{\"type\":\"result\",\"usage\":{\"output_tokens\":-4}}\n");
        assert_eq!(usage.output_tokens, None);
    }

    fn progress_of(lines: &[&str]) -> Progress {
        let mut scanner = Scanner::default();
        for line in lines {
            scanner.feed(format!("{line}\n").as_bytes());
        }
        scanner.progress().clone()
    }

    #[test]
    fn a_plan_and_edits_that_succeeded_are_followed() {
        let progress = progress_of(&[
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"p1","name":"mcp__aurora__update_plan","input":{"plan":[{"step":"Read","status":"completed"},{"step":"Write","status":"in_progress"}]}}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"e1","name":"Edit","input":{"file_path":"a.rs","old_string":"x\ny\nz","new_string":"x\nY\nY2\nz"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"e1","content":"ok"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"w1","name":"Write","input":{"file_path":"b.txt","content":"1\n2\n3"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"w1","content":"denied","is_error":true}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"w2","name":"Write","input":{"file_path":"a.rs","content":"q"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"w2","content":"ok"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"b1","name":"Bash","input":{"command":"cargo test"}}]}}"#,
        ]);
        let plan = progress.plan.clone().expect("a plan");
        assert_eq!(plan.len(), 2);
        assert_eq!(progress.plan_place(), Some((2, 2)));
        // The edit: one line out, two in; the refused write is not counted.
        assert_eq!((progress.lines_added, progress.lines_removed), (3, 1));
        assert_eq!(progress.files_edited, 1);
        assert_eq!(progress.activity.as_deref(), Some("Ran cargo test"));
    }

    #[test]
    fn plain_output_has_no_progress() {
        assert_eq!(
            progress_of(&["hello", "{\"type\":\"result\"}"]),
            Progress::default()
        );
    }

    const STREAM: &[u8] = b"{\"type\":\"system\",\"session_id\":\"s-1\"}\n\
        {\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"b1\",\"name\":\"Bash\",\"input\":{\"command\":\"ls\"}}]}}\n\
        {\"type\":\"result\",\"total_cost_usd\":0.25,\"permission_denials\":[{\"tool_name\":\"Bash\",\"tool_input\":{\"command\":\"rm x\"}}]}\n\
        NEEDS_PERSON: which one?\n";

    #[test]
    fn a_tool_without_an_adapter_is_read_as_plain_text() {
        let feed = Feed::new(None);
        feed.push(STREAM);
        assert_eq!(feed.cost(), None);
        assert_eq!(feed.finish(), None, "cost and tokens are not reported");
        assert_eq!(feed.session(), None);
        assert_eq!(feed.final_progress(), Progress::default());
        let report = feed.final_report();
        assert_eq!(report.question.as_deref(), Some("which one?"));
        assert!(report.refused.is_empty());
    }

    #[test]
    fn the_claude_adapter_reads_the_stream() {
        let feed = Feed::new(crate::runner::adapter::by_tool("claude"));
        feed.push(STREAM);
        assert_eq!(feed.cost(), Some(250_000));
        assert_eq!(feed.session().as_deref(), Some("s-1"));
        assert_eq!(
            feed.final_progress().activity.as_deref(),
            Some("Ran ls"),
            "progress is read"
        );
        assert_eq!(feed.final_report().refused.len(), 1);
    }

    #[test]
    fn an_endless_line_is_skipped_and_the_next_one_still_read() {
        let mut scanner = Scanner::default();
        scanner.feed(&vec![b'x'; MAX_LINE + 10]);
        scanner.feed(b"\n{\"total_cost_usd\":1}\n");
        assert_eq!(scanner.latest().cost_micros, Some(1_000_000));
    }
}
