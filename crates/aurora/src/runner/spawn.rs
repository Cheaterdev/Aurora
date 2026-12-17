//! Turning an agent's registry entry and a run into a process to start. The
//! command itself is built by [`aurora_exec::spawn`]; the context overrides of
//! the model and effort, which need the store's provider list, are here.

pub use aurora_exec::spawn::{Prepared, Spec, is_claude, prepare};

pub(super) fn context_args(
    command: &str,
    args: Vec<String>,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<Vec<String>, String> {
    use aurora_store::project_contexts::{Provider, provider};
    if model.is_none() && effort.is_none() {
        return Ok(args);
    }
    let provider = provider(command)
        .ok_or_else(|| "the agent command no longer supports context overrides".to_string())?;
    let mut result = Vec::with_capacity(args.len() + 4);
    // Put overrides before positional arguments, including a prompt after `--`.
    if let Some(model) = model {
        result.push(format!("--model={model}"));
    }
    if let Some(effort) = effort {
        match provider {
            Provider::Claude => result.push(format!("--effort={effort}")),
            Provider::Codex => result.push(format!("--config=model_reasoning_effort=\"{effort}\"")),
        }
    }
    let mut args = args.into_iter().peekable();
    while let Some(arg) = args.next() {
        if arg == "--" {
            result.push(arg);
            result.extend(args);
            break;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(flag, value)| (flag, Some(value)));
        let value = inline.or_else(|| args.peek().map(String::as_str));
        let overridden = (model.is_some() && matches!(flag, "--model" | "-m"))
            || (effort.is_some() && provider == Provider::Claude && flag == "--effort")
            || (effort.is_some()
                && provider == Provider::Codex
                && matches!(flag, "--config" | "-c")
                && value.is_some_and(|value| {
                    value
                        .split_once('=')
                        .is_some_and(|(key, _)| key.trim() == "model_reasoning_effort")
                }));
        if overridden {
            if inline.is_none() {
                args.next();
            }
        } else {
            result.push(arg);
        }
    }
    Ok(result)
}
