//! Output adapters: what is specific to one agent tool, chosen by the agent's
//! `tool` (or, for an agent without one, by its command's file name). An
//! adapter says how the tool's output is read on the server (cost, tokens,
//! session, progress, the final report, limit hits), how a saved session is
//! continued, and how the tool is pointed at the MCP config.
//!
//! Adapters are in-process code registered by tool name, so a later extension
//! can add one with [`register`]. A tool without an adapter still runs: its
//! output is plain text, its cost is not reported, it never resumes and gets
//! an MCP config only when its arguments name `{mcp_config}`. Local and remote
//! runs use the same adapter.

pub mod claude;

use std::collections::HashMap;
use std::sync::{LazyLock, PoisonError, RwLock};

use serde::Serialize;
use serde_json::json;

use self::claude::provider::{self, Provider};

pub struct Adapter {
    /// The tool name it is registered under.
    pub name: &'static str,
    /// How a saved session is read and continued; none: runs never resume.
    pub sessions: Option<&'static Provider>,
    /// Whether the output is read as Claude Code's `stream-json` lines (cost,
    /// tokens, progress, the final report). Plain-text signals (the
    /// `NEEDS_PERSON` line, a verdict, item marks, a limit line) are read for
    /// every tool.
    pub reads_stream: bool,
    /// The arguments, added after the agent's own, that point the program at
    /// the MCP config file; `{mcp_config}` stands for its path. Empty: none.
    pub mcp_args: fn(&[String]) -> Vec<String>,
    /// The arguments, added for a run that only answers a question, that keep
    /// the program from changing files or running commands. Empty: it has none.
    pub read_only_args: &'static [&'static str],
    /// The whole argument list of one call that can only reply: the program
    /// reads its message on standard input, has no tool, MCP server or saved
    /// session, and uses `model` within `max_cost_micros`. It is used instead
    /// of the agent's own arguments. None: the program cannot be held to
    /// that, so it cannot be the coordinator's model.
    pub judge_args: Option<JudgeArgs>,
    /// How a person can pick this tool for a team. None: it is not offered.
    pub offer: Option<Offer>,
}

/// See [`Adapter::judge_args`].
pub type JudgeArgs = fn(model: &str, max_cost_micros: Option<i64>) -> Vec<String>;

/// What a team needs to run the tool. Only a tool that can use Aurora's MCP
/// tools is worth offering: without them a planner cannot add subtasks.
pub struct Offer {
    /// The name a person knows it by.
    pub label: &'static str,
    /// The program a team starts.
    pub program: &'static str,
    /// Model name and the word for it; the first is offered first.
    pub models: &'static [(&'static str, &'static str)],
    /// A team's arguments with this tool and `model`. `current`: the team's
    /// arguments and model, when it runs this tool already.
    pub args: TeamArgs,
}

/// See [`Offer::args`].
pub type TeamArgs =
    fn(current: Option<(&[String], Option<&str>)>, model: &str) -> Result<Vec<String>, String>;

/// The registered tools a person can pick, by name.
pub fn offered() -> Vec<&'static Adapter> {
    let mut found: Vec<&'static Adapter> = REGISTRY
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .values()
        .copied()
        .filter(|adapter| adapter.offer.is_some())
        .collect();
    found.sort_by_key(|adapter| adapter.name);
    found
}

impl Adapter {
    pub fn resume_args(&self, session: &str) -> Vec<String> {
        self.sessions
            .map(|p| p.resume_args(session))
            .unwrap_or_default()
    }
}

static REGISTRY: LazyLock<RwLock<HashMap<String, &'static Adapter>>> = LazyLock::new(|| {
    let mut adapters = HashMap::new();
    adapters.insert(claude::ADAPTER.name.to_string(), &claude::ADAPTER);
    RwLock::new(adapters)
});

/// Registers `adapter` under its name (case does not matter), replacing one
/// registered before under the same name.
pub fn register(adapter: &'static Adapter) {
    REGISTRY
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(adapter.name.to_ascii_lowercase(), adapter);
}

/// The adapter registered for `tool`.
pub fn by_tool(tool: &str) -> Option<&'static Adapter> {
    REGISTRY
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&tool.trim().to_ascii_lowercase())
        .copied()
}

/// The adapter for an agent: by its tool, or for an agent without a tool by
/// the file name of its command (as before tools existed).
pub fn for_agent(tool: Option<&str>, command: &str) -> Option<&'static Adapter> {
    match tool.map(str::trim).filter(|t| !t.is_empty()) {
        Some(tool) => by_tool(tool),
        None => provider::for_command(command).and_then(|p| by_tool(p.name)),
    }
}

/// An MCP config file for a run: its text and the arguments that name it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Mcp {
    pub text: String,
    pub args: Vec<String>,
}

impl Mcp {
    pub fn config(&self) -> aurora_exec::spawn::McpConfig<'_> {
        aurora_exec::spawn::McpConfig {
            text: &self.text,
            args: &self.args,
        }
    }
}

/// The MCP config of a run whose agent has `args`, reaching the server at
/// `server_url` with the run's `key`: needed when the arguments name
/// `{mcp_config}` or the adapter adds arguments of its own.
pub fn mcp(adapter: Option<&Adapter>, args: &[String], server_url: &str, key: &str) -> Option<Mcp> {
    let added = adapter.map(|a| (a.mcp_args)(args)).unwrap_or_default();
    let named = args.iter().any(|a| a.contains("{mcp_config}"));
    if added.is_empty() && !named {
        return None;
    }
    let config = json!({ "mcpServers": { "aurora": {
        "type": "http",
        "url": format!("{server_url}/mcp"),
        "headers": { "Authorization": format!("Bearer {key}") },
    } } });
    Some(Mcp {
        text: config.to_string(),
        args: added,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none(_: &[String]) -> Vec<String> {
        Vec::new()
    }

    static PLAIN_TOOL: Adapter = Adapter {
        name: "Sample-Tool",
        sessions: None,
        reads_stream: false,
        mcp_args: none,
        read_only_args: &[],
        judge_args: None,
        offer: None,
    };

    #[test]
    fn adapters_are_chosen_by_tool_then_by_command() {
        assert_eq!(by_tool("claude").map(|a| a.name), Some("claude"));
        assert_eq!(by_tool(" Claude ").map(|a| a.name), Some("claude"));
        // The tool decides, not the command's file name.
        assert_eq!(
            for_agent(Some("claude"), "stub_agent").map(|a| a.name),
            Some("claude")
        );
        assert!(for_agent(Some("codex"), "claude").is_none());
        // Without a tool, the command's file name, as before.
        assert_eq!(
            for_agent(None, "C:\\tools\\claude.exe").map(|a| a.name),
            Some("claude")
        );
        assert_eq!(
            for_agent(Some(""), "fake_agent").map(|a| a.name),
            Some("claude")
        );
        assert!(for_agent(None, "aider").is_none());
    }

    #[test]
    fn an_adapter_can_be_registered_by_name() {
        assert!(by_tool("sample-tool").is_none());
        register(&PLAIN_TOOL);
        let found = for_agent(Some("SAMPLE-TOOL"), "anything").expect("registered");
        assert_eq!(found.name, "Sample-Tool");
        assert!(found.resume_args("s1").is_empty());
        assert_eq!(by_tool("claude").map(|a| a.name), Some("claude"));
    }

    #[test]
    fn the_mcp_config_follows_the_adapter_and_the_arguments() {
        let claude = by_tool("claude");
        let made = mcp(claude, &[], "http://h:1", "k1").expect("claude gets one");
        assert_eq!(made.args, ["--mcp-config", "{mcp_config}"]);
        assert!(made.text.contains("http://h:1/mcp"), "{}", made.text);
        assert!(made.text.contains("Bearer k1"), "{}", made.text);
        let own = ["--mcp-config".to_string(), "x.json".to_string()];
        assert_eq!(mcp(claude, &own, "u", "k"), None);
        let named = ["--config={mcp_config}".to_string()];
        let made = mcp(claude, &named, "u", "k").expect("named");
        assert!(made.args.is_empty());
        // A tool without an adapter: only when its arguments name the file.
        assert_eq!(mcp(None, &[], "u", "k"), None);
        assert!(mcp(None, &named, "u", "k").is_some());
    }
}
