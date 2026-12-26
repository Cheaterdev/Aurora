//! The Claude adapter: Claude Code's `stream-json` output (cost, tokens,
//! session, progress, the final report, limit hits) and its MCP flag.

pub mod limit;
pub mod provider;
pub mod usage;

use super::Adapter;

pub static ADAPTER: Adapter = Adapter {
    name: "claude",
    sessions: Some(&provider::CLAUDE),
    reads_stream: true,
    mcp_args,
    read_only_args: &[
        "--disallowedTools",
        "Edit",
        "Write",
        "NotebookEdit",
        "Bash",
        "PowerShell",
    ],
};

/// `--mcp-config <file>`, unless the agent's own arguments already point it at
/// a config.
fn mcp_args(args: &[String]) -> Vec<String> {
    let has_own = args
        .iter()
        .any(|a| a.contains("--mcp-config") || a.contains("{mcp_config}"));
    if has_own {
        Vec::new()
    } else {
        vec!["--mcp-config".to_string(), "{mcp_config}".to_string()]
    }
}
