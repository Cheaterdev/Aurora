//! Recognising that the model provider's usage limit (a rate limit or a window
//! limit such as the 5-hour one) ended a run, from what the agent printed.
//!
//! Agents print it in different shapes. Claude Code's `stream-json` ends with
//! a result line such as
//!
//! ```json
//! {"type":"result","is_error":true,"result":"Claude AI usage limit reached|1760000000"}
//! ```
//!
//! (the number after `|` is the reset time in seconds since the epoch), others
//! print a plain line to the error output ("5-hour limit reached ∙ resets 3pm",
//! "429 rate limit exceeded"). A line counts when it names a limit; a JSON line
//! only when it is also an error, so an assistant message that talks about rate
//! limits is not one. The caller decides whether the run really ended because
//! of it: the process must have failed, and the line must be among the last
//! ones printed.

use serde_json::Value;

/// A plain line longer than this is not a message from the provider.
const MAX_PLAIN_LINE: usize = 500;

/// What a line said about a usage limit. `reset_at` is milliseconds since the
/// epoch, when the line gave a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seen {
    pub reset_at: Option<i64>,
}

/// Whether `line` (one line of output, without its newline) is the provider
/// reporting that a usage limit was reached.
pub fn in_line(line: &str) -> Option<Seen> {
    let line = line.trim();
    if line.starts_with('{') {
        let Ok(Value::Object(object)) = serde_json::from_str::<Value>(line) else {
            return None;
        };
        let is_error = object.get("is_error").and_then(Value::as_bool) == Some(true)
            || object.get("type").and_then(Value::as_str) == Some("error")
            || object.get("error").is_some_and(|e| !e.is_null());
        if !is_error {
            return None;
        }
        let mut text = String::new();
        for name in ["result", "message", "error", "text"] {
            match object.get(name) {
                Some(Value::String(s)) => push(&mut text, s),
                Some(Value::Object(inner)) => {
                    for key in ["message", "type"] {
                        if let Some(s) = inner.get(key).and_then(Value::as_str) {
                            push(&mut text, s);
                        }
                    }
                }
                _ => {}
            }
        }
        if !names_a_limit(&text) {
            return None;
        }
        let reset_at = ["resetsAt", "resets_at", "reset_at", "resetAt"]
            .iter()
            .find_map(|name| object.get(*name).and_then(Value::as_i64))
            .and_then(epoch_ms)
            .or_else(|| after_bar(&text));
        return Some(Seen { reset_at });
    }
    if line.len() > MAX_PLAIN_LINE || !names_a_limit(line) {
        return None;
    }
    Some(Seen {
        reset_at: after_bar(line),
    })
}

fn push(into: &mut String, more: &str) {
    if !into.is_empty() {
        into.push(' ');
    }
    into.push_str(more);
}

fn names_a_limit(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    let has = |needle: &str| text.contains(needle);
    has("usage limit")
        || has("hit your limit")
        || has("rate limit")
        || has("rate_limit")
        || has("ratelimit")
        || has("too many requests")
        || (has("quota") && has("exceeded"))
        || (has("limit reached")
            && (has("hour") || has("weekly") || has("daily") || has("session")))
}

/// `...limit reached|1760000000`: the reset time after a bar.
fn after_bar(text: &str) -> Option<i64> {
    let (_, rest) = text.rsplit_once('|')?;
    let digits: String = rest
        .trim()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    epoch_ms(digits.parse().ok()?)
}

/// Seconds (10 digits) or milliseconds (13 digits) since the epoch, between
/// 2001 and 2286; anything else is not a time.
fn epoch_ms(number: i64) -> Option<i64> {
    match number {
        1_000_000_000..=9_999_999_999 => Some(number * 1000),
        1_000_000_000_000..=9_999_999_999_999 => Some(number),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_claude_code_result_line_is_a_limit_hit_with_its_reset_time() {
        let seen = in_line(
            r#"{"type":"result","subtype":"success","is_error":true,"result":"Claude AI usage limit reached|1760000000"}"#,
        );
        assert_eq!(
            seen,
            Some(Seen {
                reset_at: Some(1_760_000_000_000)
            })
        );
    }

    #[test]
    fn a_window_limit_line_without_a_time_is_a_limit_hit_without_reset() {
        let seen = in_line("5-hour limit reached ∙ resets 3pm");
        assert_eq!(seen, Some(Seen { reset_at: None }));
        let seen = in_line("Error: 429 Too Many Requests (rate_limit_error)");
        assert_eq!(seen, Some(Seen { reset_at: None }));
    }

    #[test]
    fn a_reset_time_field_is_read_in_seconds_or_milliseconds() {
        let a = in_line(
            r#"{"error":{"type":"rate_limit_error","message":"slow down"},"resetsAt":1760000000}"#,
        );
        assert_eq!(a.and_then(|s| s.reset_at), Some(1_760_000_000_000));
        let b =
            in_line(r#"{"is_error":true,"result":"usage limit reached","reset_at":1760000000123}"#);
        assert_eq!(b.and_then(|s| s.reset_at), Some(1_760_000_000_123));
        let c = in_line(r#"{"is_error":true,"result":"usage limit reached|12"}"#);
        assert_eq!(c, Some(Seen { reset_at: None }));
    }

    #[test]
    fn talk_about_limits_that_is_not_an_error_is_not_a_hit() {
        assert_eq!(
            in_line(r#"{"type":"assistant","message":{"content":"I added a rate limit"}}"#),
            None
        );
        assert_eq!(
            in_line(r#"{"type":"result","is_error":false,"result":"done: rate limit added"}"#),
            None
        );
        assert_eq!(in_line("compiling the project"), None);
        assert_eq!(in_line(&format!("rate limit {}", "x".repeat(600))), None);
    }
}
