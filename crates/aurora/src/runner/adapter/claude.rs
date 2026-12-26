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
    judge_args: Some(judge_args),
};

fn judge_args(model: &str, max_cost_micros: Option<i64>) -> Vec<String> {
    let mut args: Vec<String> = [
        "-p",
        "--output-format",
        "stream-json",
        "--verbose",
        "--tools",
        "",
        "--strict-mcp-config",
        "--safe-mode",
        "--disable-slash-commands",
        "--no-session-persistence",
    ]
    .map(String::from)
    .to_vec();
    args.push(format!("--model={model}"));
    if let Some(micros) = max_cost_micros {
        args.push(format!("--max-budget-usd={}", micros as f64 / 1_000_000.0));
    }
    args
}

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
