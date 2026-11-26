//! `aurora import-plan`: reads one project from an It's a Plan server over its
//! REST API and writes an import bundle (`docs/import.md`). It only sends `GET`
//! requests. The API key comes from an environment variable the command names
//! and is never printed or stored.

mod client;
mod fit;
mod read;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow, bail};

pub use read::Summary;

use crate::config::{Command, USAGE};

/// What `aurora import-plan` was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanConfig {
    pub url: String,
    /// The name of the variable that holds the key, never the key.
    pub token_env: String,
    pub project: String,
    pub out: PathBuf,
    pub allow_http: bool,
    /// With `--import-now`: the import to run on the bundle.
    pub import: Option<Box<super::ImportConfig>>,
}

pub(crate) fn parse(
    mut args: impl Iterator<Item = String>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Command> {
    let (mut url, mut token_env, mut project, mut out) = (None, None, None, None);
    let mut allow_http = false;
    let mut import_now = false;
    // Handed to `aurora import` as they are.
    let mut import_args = Vec::new();
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => {
                (flag.to_owned(), Some(value.to_owned()))
            }
            _ => (arg, None),
        };
        match (flag.as_str(), inline) {
            ("--help" | "-h", _) => return Ok(Command::Help),
            ("--allow-http", None) => allow_http = true,
            ("--import-now", None) => import_now = true,
            ("--into-existing" | "--dry-run" | "--no-backup" | "--allow-unsafe-location", None) => {
                import_args.push(flag);
            }
            ("--db" | "--map-users" | "--backup-dir", inline) => {
                let Some(value) = inline.or_else(|| args.next()) else {
                    bail!("{flag} needs a value");
                };
                import_args.push(format!("{flag}={value}"));
            }
            ("--url" | "--token-env" | "--project" | "--out", inline) => {
                let Some(value) = inline.or_else(|| args.next()) else {
                    bail!("{flag} needs a value");
                };
                match flag.as_str() {
                    "--url" => url = Some(value),
                    "--token-env" => token_env = Some(value),
                    "--project" => project = Some(value),
                    _ => out = Some(PathBuf::from(value)),
                }
            }
            // The argument is not repeated: it may be a key typed by mistake.
            _ => bail!("unknown argument for `aurora import-plan`\n\n{USAGE}"),
        }
    }
    let (Some(url), Some(token_env), Some(project), Some(out)) = (url, token_env, project, out)
    else {
        bail!("`aurora import-plan` needs --url, --token-env, --project and --out\n\n{USAGE}");
    };
    let variable = !token_env.is_empty()
        && token_env
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !token_env.starts_with(|c: char| c.is_ascii_digit());
    if !variable {
        bail!("--token-env takes the name of an environment variable, not the key itself");
    }
    let import = if import_now {
        let mut all = vec![out.to_string_lossy().into_owned()];
        all.extend(import_args);
        match super::parse(all.into_iter(), env)? {
            Command::Import(config) => Some(Box::new(config)),
            other => return Ok(other),
        }
    } else if import_args.is_empty() {
        None
    } else {
        bail!("{} only works with --import-now", import_args[0]);
    };
    Ok(Command::ImportPlan(PlanConfig {
        url,
        token_env,
        project,
        out,
        allow_http,
        import,
    }))
}

pub fn render_summary(summary: &Summary) -> String {
    let mut out = format!("{:14} {:>8} {:>8}\n", "kind", "read", "written");
    for (kind, (read, written)) in &summary.counts {
        out.push_str(&format!("{kind:14} {read:>8} {written:>8}\n"));
    }
    if summary.rate_limit_waits > 0 {
        out.push_str(&format!(
            "Waited for the rate limit {} times.\n",
            summary.rate_limit_waits
        ));
    }
    out.push_str("Not imported:\n");
    for (what, count) in &summary.not_imported {
        out.push_str(&format!("  {what}: {count}\n"));
    }
    out.push_str(
        "  never read: document history and comments, initiative comments and files, issue \
         history and time entries, roles, cycles, saved views, dashboards, note boards, \
         automations, webhooks, agents\n",
    );
    if !summary.changed.is_empty() {
        out.push_str("Changed to fit:\n");
        for line in &summary.changed {
            out.push_str(&format!("  {line}\n"));
        }
    }
    out
}

/// Reads the project and writes the bundle. Returns the report to print.
async fn export(config: &PlanConfig, token: &str) -> Result<String> {
    let mut client = client::Client::new(&config.url, token, config.allow_http)?;
    let (bundle, summary) = read::read(&mut client, &config.project)
        .await
        .context("reading the tracker; no bundle was written")?;
    let mut text = serde_json::to_string_pretty(&bundle)?;
    let mut report = render_summary(&summary);
    // A key pasted into a comment or a title must not travel on.
    if text.contains(token) {
        text = text.replace(token, "[removed key]");
        report = report.replace(token, "[removed key]");
        report.push_str("The key itself appeared in the project's text and was removed.\n");
    }
    // The same checks the import makes, so a bad bundle shows up here.
    aurora_store::import::parse(&text).context("the data read does not make a valid bundle")?;
    aurora_store::fsio::write_atomic(&config.out, text.as_bytes())
        .with_context(|| format!("cannot write {}", config.out.display()))?;
    report.push_str(&format!("Bundle written to {}\n", config.out.display()));
    Ok(report)
}

pub async fn run(config: &PlanConfig) -> ExitCode {
    let token = std::env::var(&config.token_env)
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| {
            anyhow!(
                "the environment variable {} is not set or empty",
                config.token_env
            )
        });
    let outcome = match token {
        Ok(token) => export(config, &token).await,
        Err(err) => Err(err),
    };
    match outcome {
        Ok(report) => print!("{report}"),
        Err(err) => {
            eprintln!("aurora: {err:#}");
            return ExitCode::FAILURE;
        }
    }
    match &config.import {
        Some(import) => super::run(import).await,
        None => ExitCode::SUCCESS,
    }
}
