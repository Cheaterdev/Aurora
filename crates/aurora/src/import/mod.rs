//! `aurora import`: loads an import bundle (`docs/import.md`) into the data
//! file, or with `--verify` compares the two. Offline: it claims the `.running`
//! marker, so it refuses while a server holds the file. An import takes a
//! backup first and runs in one transaction.

pub mod plan;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use aurora_store::import::{self, Bundle, Options, Report, Verification};
use aurora_store::{OpenOptions, Store, default_backup_dir, now_millis};

use crate::config::{Command, Config, USAGE};
use crate::passwd::Claim;

pub const EXIT_MISMATCH: u8 = 2;

/// What `aurora import` was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportConfig {
    pub bundle: PathBuf,
    pub db_path: PathBuf,
    pub map_users: Option<PathBuf>,
    pub backup_dir: Option<PathBuf>,
    pub into_existing: bool,
    pub dry_run: bool,
    pub no_backup: bool,
    pub verify: bool,
    pub allow_unsafe_location: bool,
}

pub(crate) fn parse(
    mut args: impl Iterator<Item = String>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Command> {
    let mut config = ImportConfig {
        bundle: PathBuf::new(),
        db_path: env("AURORA_DB").map_or_else(|| Config::default().db_path, PathBuf::from),
        map_users: None,
        backup_dir: env("AURORA_BACKUP_DIR").map(PathBuf::from),
        into_existing: false,
        dry_run: false,
        no_backup: false,
        verify: false,
        allow_unsafe_location: matches!(
            env("AURORA_ALLOW_UNSAFE_LOCATION").as_deref(),
            Some("1" | "true")
        ),
    };
    let mut bundle = None;
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => {
                (flag.to_owned(), Some(value.to_owned()))
            }
            _ => (arg, None),
        };
        match (flag.as_str(), inline) {
            ("--help" | "-h", _) => return Ok(Command::Help),
            ("--into-existing", None) => config.into_existing = true,
            ("--dry-run", None) => config.dry_run = true,
            ("--no-backup", None) => config.no_backup = true,
            ("--verify", None) => config.verify = true,
            ("--allow-unsafe-location", None) => config.allow_unsafe_location = true,
            ("--db" | "--map-users" | "--backup-dir", inline) => {
                let Some(value) = inline.or_else(|| args.next()) else {
                    bail!("{flag} needs a value");
                };
                let value = PathBuf::from(value);
                match flag.as_str() {
                    "--db" => config.db_path = value,
                    "--map-users" => config.map_users = Some(value),
                    _ => config.backup_dir = Some(value),
                }
            }
            (name, None) if !name.starts_with("--") => {
                if bundle.replace(PathBuf::from(name)).is_some() {
                    bail!("`aurora import` takes one bundle file\n\n{USAGE}");
                }
            }
            _ => bail!("unknown argument {flag:?} for `aurora import`\n\n{USAGE}"),
        }
    }
    let Some(bundle) = bundle else {
        bail!("`aurora import` needs the bundle file\n\n{USAGE}");
    };
    if config.verify && (config.dry_run || config.map_users.is_some() || config.into_existing) {
        bail!("--verify only compares; it takes no --dry-run, --map-users or --into-existing");
    }
    config.bundle = bundle;
    Ok(Command::Import(config))
}

pub async fn run(config: &ImportConfig) -> ExitCode {
    let outcome = if config.verify {
        verify(config).map(|found| {
            print!("{}", render_verification(&found));
            if found.matches() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(EXIT_MISMATCH)
            }
        })
    } else {
        load(config).await.map(|report| {
            print!("{}", render_report(&report));
            ExitCode::SUCCESS
        })
    };
    outcome.unwrap_or_else(|err| {
        eprintln!("aurora: {err:#}");
        ExitCode::FAILURE
    })
}

fn read_bundle(config: &ImportConfig) -> Result<Bundle> {
    // Without this, opening would create an empty database at a mistyped path.
    if !config.db_path.is_file() {
        bail!(
            "cannot open {}: no such database file",
            config.db_path.display()
        );
    }
    let path = &config.bundle;
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    import::parse(&text).with_context(|| format!("reading {}", path.display()))
}

fn read_user_map(config: &ImportConfig) -> Result<BTreeMap<String, String>> {
    let Some(path) = &config.map_users else {
        return Ok(BTreeMap::new());
    };
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| {
        format!(
            "{} must be a JSON object of source name or email to Aurora user name",
            path.display()
        )
    })
}

/// Imports the bundle, or with `dry_run` reports what an import would do.
pub async fn load(config: &ImportConfig) -> Result<Report> {
    let bundle = read_bundle(config)?;
    let options = Options {
        users: read_user_map(config)?,
        into_existing: config.into_existing,
        dry_run: config.dry_run,
    };
    let db_path = &config.db_path;
    let claim = Claim::take(db_path)?;
    let backup_dir = config
        .backup_dir
        .clone()
        .unwrap_or_else(|| default_backup_dir(db_path));
    if !config.dry_run && !config.no_backup {
        match crate::backups::backup_now(db_path, &backup_dir, None) {
            Ok((folder, _)) => println!("Backup written to {}", folder.display()),
            Err(err) => {
                claim.release();
                return Err(err).context("taking a backup; nothing was imported");
            }
        }
    }
    let open = OpenOptions {
        backup_dir: Some(backup_dir),
        allow_unsafe_location: config.allow_unsafe_location,
        marker_claimed: true,
        ..OpenOptions::default()
    };
    let store = match Store::open_with(db_path, &open) {
        Ok(store) => store,
        Err(err) => {
            claim.release();
            return Err(err).with_context(|| format!("opening {}", db_path.display()));
        }
    };
    let outcome = store
        .write(move |tx| import::import(tx, now_millis(), &bundle, &options))
        .await;
    // Closing removes the marker; a failed close leaves it, as for a server.
    store.close().await;
    outcome.context("importing; nothing was imported")
}

/// Compares the bundle with the database without writing to it.
pub fn verify(config: &ImportConfig) -> Result<Verification> {
    let bundle = read_bundle(config)?;
    let claim = Claim::take(&config.db_path)?;
    let found = import::verify_file(&config.db_path, &bundle);
    claim.release();
    found.with_context(|| format!("verifying {}", config.db_path.display()))
}

pub fn render_report(report: &Report) -> String {
    let mut out = if report.dry_run {
        format!(
            "Dry run for project {}: nothing was changed.\n",
            report.project
        )
    } else {
        format!("Imported project {}.\n", report.project)
    };
    out.push_str(&format!(
        "{:14} {:>8} {:>8} {:>8}\n",
        "kind", "created", "updated", "skipped"
    ));
    for (kind, count) in &report.counts {
        out.push_str(&format!(
            "{kind:14} {:>8} {:>8} {:>8}\n",
            count.created, count.updated, count.skipped
        ));
    }
    if !report.unmapped_users.is_empty() {
        out.push_str("Users without a mapping (see --map-users):\n");
        for name in &report.unmapped_users {
            out.push_str(&format!("  {name}\n"));
        }
    }
    if !report.unassigned.is_empty() {
        let numbers: Vec<String> = report.unassigned.iter().map(i64::to_string).collect();
        out.push_str(&format!(
            "Issues left without an assignee: {}\n",
            numbers.join(", ")
        ));
    }
    if !report.not_imported.is_empty() {
        out.push_str("Not imported:\n");
        for line in &report.not_imported {
            out.push_str(&format!("  {line}\n"));
        }
    }
    out
}

pub fn render_verification(found: &Verification) -> String {
    let mut out = format!(
        "Project {}\n{:10} {:>8} {:>8}\n",
        found.project, "kind", "bundle", "found"
    );
    for (kind, count) in &found.counts {
        out.push_str(&format!(
            "{kind:10} {:>8} {:>8}\n",
            count.expected, count.found
        ));
    }
    if !found.missing_numbers.is_empty() {
        let numbers: Vec<String> = found.missing_numbers.iter().map(i64::to_string).collect();
        out.push_str(&format!("Missing issue numbers: {}\n", numbers.join(", ")));
    }
    out.push_str(if found.matches() {
        "The counts match.\n"
    } else {
        "MISMATCH.\n"
    });
    out
}
