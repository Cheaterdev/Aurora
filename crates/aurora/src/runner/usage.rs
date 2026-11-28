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

use std::sync::Mutex;

use aurora_store::runs::Usage;
use aurora_store::workflow_marks::ItemMark;
use aurora_store::workflow_plan::PlanVerdict;
use serde_json::Value;
use tokio::sync::watch;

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
    session: Option<String>,
    /// Lines read so far, and the latest one that reported a usage limit.
    lines: u64,
    limit: Option<(u64, limit::Seen)>,
    /// The question of the latest non-empty line, for an agent that prints
    /// plain text.
    asked: Option<String>,
    /// The same for a verdict on a workflow's plan.
    verdict: Option<PlanVerdict>,
    /// The batch item marks the lines so far end with.
    items: Vec<ItemMark>,
    /// The latest result line of an agent that streams JSON.
    last_report: Option<FinalReport>,
}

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
        if !text.is_empty() {
            self.asked = report::question_in(text);
            self.verdict = PlanVerdict::in_line(text);
        }
        ItemMark::follow(&mut self.items, text);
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
}

impl Feed {
    /// `provider`: the agent program's provider, to read its session too.
    pub fn new(provider: Option<&'static Provider>) -> Feed {
        Feed {
            scanner: Mutex::new(Scanner {
                provider,
                ..Scanner::default()
            }),
            cost: watch::channel(None).0,
            session: watch::channel(None).0,
        }
    }

    pub fn push(&self, bytes: &[u8]) {
        let (changed, cost, session) = {
            let mut scanner = self
                .scanner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                scanner.feed(bytes),
                scanner.latest().cost_micros,
                scanner.session().map(str::to_string),
            )
        };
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
                refused: found.refused.clone(),
                verdict: found.verdict.clone(),
                items: found.items.clone(),
            },
            None => FinalReport {
                question: scanner.asked.clone(),
                refused: Vec::new(),
                verdict: scanner.verdict.clone(),
                items: scanner.items.clone(),
            },
        }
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

    #[test]
    fn an_endless_line_is_skipped_and_the_next_one_still_read() {
        let mut scanner = Scanner::default();
        scanner.feed(&vec![b'x'; MAX_LINE + 10]);
        scanner.feed(b"\n{\"total_cost_usd\":1}\n");
        assert_eq!(scanner.latest().cost_micros, Some(1_000_000));
    }
}
