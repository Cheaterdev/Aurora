//! What is specific to one agent program when a run uses a context: how to
//! tell it to continue a saved session, how to read the session it reports
//! from its output, and how to tell that a session could not be continued.
//!
//! The core never interprets a session reference; only this module does. A
//! program without a provider here runs without resuming: it gets no resume
//! argument and its output is not read for a session.
//!
//! The Claude program is recognised by its file name (`claude`). It must be
//! started with `--output-format stream-json` (in the agent's arguments) for
//! its session id to be seen: every message of that stream carries
//! `session_id`. The `fake_agent` example of this repository speaks the same
//! protocol so the behaviour can be tested offline.

use std::path::Path;
use std::time::Duration;

use serde_json::Value;

pub mod report;

/// An error this soon after the start of a resumed run, with no session
/// reported, counts as a resume that did not work.
pub const QUICK_FAILURE: Duration = Duration::from_secs(20);

/// The longest session reference kept (the store's cap).
const MAX_SESSION_CHARS: usize = aurora_store::contexts::MAX_SESSION_REF_CHARS;

pub struct Provider {
    pub name: &'static str,
    /// The arguments that make the program continue `session`.
    resume_args: fn(&str) -> Vec<String>,
    /// The session the program reports in one line of its standard output.
    session_in_line: fn(&str) -> Option<String>,
    /// What the program says when the session to continue is gone.
    pub gone_text: &'static str,
}

impl Provider {
    pub fn resume_args(&self, session: &str) -> Vec<String> {
        (self.resume_args)(session)
    }

    /// The arguments that make the program start a session of its own from
    /// `session`, which is not written to.
    pub fn fork_args(&self, session: &str) -> Vec<String> {
        let mut args = self.resume_args(session);
        args.push("--fork-session".to_string());
        args
    }

    pub fn session_in_line(&self, line: &str) -> Option<String> {
        (self.session_in_line)(line).filter(|session| {
            !session.is_empty()
                && session.chars().count() <= MAX_SESSION_CHARS
                && !session.contains('\0')
        })
    }

    pub fn session_gone(&self, text: &str) -> bool {
        text.contains(self.gone_text)
    }

    /// Whether a run that tried to continue a session ended in a way that says
    /// the session could not be continued: the program said so, or it failed
    /// at once without ever reporting a session.
    pub fn resume_failed(
        &self,
        output: &str,
        exited_ok: bool,
        session_reported: bool,
        ran_for: Duration,
    ) -> bool {
        if exited_ok {
            return false;
        }
        self.session_gone(output) || (!session_reported && ran_for < QUICK_FAILURE)
    }
}

fn claude_resume(session: &str) -> Vec<String> {
    vec!["--resume".to_string(), session.to_string()]
}

fn claude_session(line: &str) -> Option<String> {
    let line = line.trim();
    if !line.starts_with('{') || !line.contains("session_id") {
        return None;
    }
    let Value::Object(object) = serde_json::from_str::<Value>(line).ok()? else {
        return None;
    };
    object
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_string)
}

pub(crate) static CLAUDE: Provider = Provider {
    name: "claude",
    resume_args: claude_resume,
    session_in_line: claude_session,
    gone_text: "No conversation found with session ID",
};

/// The provider for an agent's command, if there is one.
pub fn for_command(command: &str) -> Option<&'static Provider> {
    let stem = Path::new(command).file_stem()?.to_str()?;
    if stem.eq_ignore_ascii_case("claude")
        || stem.eq_ignore_ascii_case("fake_agent")
        || stem.eq_ignore_ascii_case("fake-agent")
    {
        Some(&CLAUDE)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_session_is_read_from_a_stream_line() {
        let provider = for_command("claude").unwrap();
        assert_eq!(
            provider.session_in_line(r#"{"type":"system","subtype":"init","session_id":"abc-1"}"#),
            Some("abc-1".to_string())
        );
        assert_eq!(provider.session_in_line("plain text session_id"), None);
        assert_eq!(provider.session_in_line(r#"{"type":"result"}"#), None);
        assert_eq!(provider.session_in_line(r#"{"session_id":""}"#), None);
        assert_eq!(provider.session_in_line(r#"{"session_id":7}"#), None);
    }

    #[test]
    fn programs_are_recognised_by_file_name() {
        assert!(for_command("claude").is_some());
        assert!(for_command("C:\\tools\\Claude.exe").is_some());
        assert!(for_command("/opt/bin/fake_agent").is_some());
        assert!(for_command("aider").is_none());
    }

    #[test]
    fn a_resume_that_fails_at_once_without_a_session_counts_as_failed() {
        let provider = for_command("claude").unwrap();
        let quick = Duration::from_secs(1);
        assert!(provider.resume_failed("", false, false, quick));
        assert!(provider.resume_failed(
            "No conversation found with session ID: x",
            false,
            true,
            Duration::from_secs(600)
        ));
        assert!(
            !provider.resume_failed("", false, true, quick),
            "it did start"
        );
        assert!(
            !provider.resume_failed("", true, false, quick),
            "it succeeded"
        );
        assert!(!provider.resume_failed("", false, false, Duration::from_secs(60)));
    }
}
