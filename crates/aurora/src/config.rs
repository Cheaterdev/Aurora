use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};

pub const USAGE: &str = "\
Usage: aurora [--db <path>] [--host <ip>] [--port <port>] [--backup-dir <path>]
              [--allow-unsafe-location] [--public-url <url>] [--max-runs <n>]

  --db <path>          SQLite database file   (env AURORA_DB,   default aurora.db)
  --host <ip>          address to listen on   (env AURORA_HOST, default 127.0.0.1)
  --port <port>        TCP port to listen on  (env AURORA_PORT, default 8787)
  --backup-dir <path>  where backups are kept (env AURORA_BACKUP_DIR,
                       default <db file name>.backups next to the database)
  --allow-unsafe-location
                       use a network or cloud-synced folder anyway, development
                       only (env AURORA_ALLOW_UNSAFE_LOCATION=1)
  --public-url <url>   the http(s) address people reach this server at, for
                       absolute links in agent prompts (env AURORA_PUBLIC_URL,
                       default none: links stay relative)
  --max-runs <n>       how many agent runs may go at once, all agents together;
                       more wait in a queue (env AURORA_MAX_RUNS, 1 to 64,
                       default 4)
  --backup-every-hours <n>
                       take a full backup this often while running
                       (env AURORA_BACKUP_EVERY_HOURS, 1 to 8760, default off)
  --backup-keep <n>    scheduled backups to keep (env AURORA_BACKUP_KEEP,
                       1 to 1000, default 14)
  --drill-every-hours <n>
                       restore the newest backup into a scratch folder this
                       often and compare it with its manifest (env
                       AURORA_DRILL_EVERY_HOURS, 1 to 8760, 0 turns it off,
                       default 24)
  --retain-events-days <n>
                       remove operational events (backup reports, the start
                       event of finished runs) older than this; the audit
                       trail is never removed (env AURORA_RETAIN_EVENTS_DAYS,
                       1 to 3650, default off)
  --retain-transcripts-days <n>
                       delete transcripts of runs that ended longer ago than
                       this (env AURORA_RETAIN_TRANSCRIPTS_DAYS, 1 to 3650,
                       default off)
  --retain-transcripts-mb <n>
                       delete the oldest finished transcripts until the rest
                       fit in this many megabytes (env
                       AURORA_RETAIN_TRANSCRIPTS_MB, default off)
  --retain-webhook-log-days <n>
                       remove the webhook delivery log (deliveries and their
                       tries) that settled longer ago than this (env
                       AURORA_RETAIN_WEBHOOK_LOG_DAYS, 1 to 3650, default off)
  --worker-program <file>
                       the Windows aurora-worker.exe the owner can download on
                       the Workers page (env AURORA_WORKER_PROGRAM, default
                       aurora-worker.exe beside this program)
  --allow-insecure-webhooks
                       let webhooks use plain http and reach private
                       addresses (env AURORA_ALLOW_INSECURE_WEBHOOKS=1)
  --webhook-allow-host <host>
                       let webhooks reach this host even if it resolves to a
                       private address; repeat for more (env
                       AURORA_WEBHOOK_ALLOW_HOSTS, comma separated)
  --tls-cert <file>    serve HTTPS with this PEM certificate chain (env
  --tls-key <file>     AURORA_TLS_CERT) and this PEM private key (env
                       AURORA_TLS_KEY); give both or neither. A renewed
                       certificate is picked up by restarting the server
  --trust-proxy        read the client address from X-Forwarded-For, for a
                       reverse proxy you run (env AURORA_TRUST_PROXY=1)
  --signin-failures-per-user <n>, --signin-failures-per-address <n>
                       failed sign-ins allowed in 15 minutes before 429 (env
                       AURORA_SIGNIN_FAILURES_PER_USER, default 5, and
                       AURORA_SIGNIN_FAILURES_PER_ADDRESS, default 20; 0 is off)
  --api-rate-per-key <n>, --api-rate-per-address <n>
                       API calls per minute for one key (env
                       AURORA_API_RATE_PER_KEY, default 600) and for one
                       address without valid credentials (env
                       AURORA_API_RATE_PER_ADDRESS, default 120); 0 is off

Flags override environment variables.

       aurora backup [--db <path>] [--to <folder>] [--keep <n>]

  Takes a full backup (database and transcripts) into a new folder under
  --to (default: the backup folder), while a server may be running. With --keep
  older backups beyond n are deleted afterwards (the newest verified backup is
  never deleted).

       aurora restore <backup folder> [--db <path>] [--force]

  Restores a backup into a clean location: it refuses if the database file
  already exists. Verifies every file first. With --force, files in the way are
  moved to a replaced-<time> folder beside the database, never deleted; stop the
  server first (see docs/operations.md).

       aurora recover [--db <path>] [--from <backup folder>] [--force]

  Restores the newest verified backup (--from: the folder holding the backups,
  default the backup folder of --db; it may also be one backup) and says what
  time the restored state is from and how much may be missing. Refuses to touch
  an existing database unless --force, which moves it aside as `restore` does.

       aurora check [--db <path>] [--json]

  Runs the invariant checks on a database without changing it (see
  docs/operations.md). Works on an offline file, a copy, or beside a running
  server. Exit code 0: every check passed, 1: a check failed, 2: the database
  could not be opened.

       aurora service install [--name <name>] [--now] [--user <account>] [server flags]
       aurora service uninstall [--name <name>]

  Installs the server as a Windows service or a systemd unit (run it as
  administrator / root) that starts at boot and restarts after a failure, at
  most 5 times in 10 minutes. The server flags given are what the service runs
  with; relative paths are made absolute and environment variables are not
  saved. --now also starts it, --user (systemd) picks the account. Why it
  stopped: the file aurora-service.log beside the database on Windows,
  `journalctl -u <name>` on Linux. uninstall stops and removes it (see
  docs/operations.md).

       aurora compact [--db <path>]

  Rewrites the database file without its free pages, after events or
  transcripts were trimmed. Run it with the server stopped; it refuses while the
  server holds the file and needs free disk space about the size of the
  database (see docs/operations.md).

       aurora import <bundle.json> [--db <path>] [--map-users <file.json>]
                     [--dry-run] [--into-existing] [--no-backup] [--backup-dir <path>]
       aurora import --verify <bundle.json> [--db <path>]

  Loads a project from an import bundle (see docs/import.md), or with --verify
  compares the bundle with the database (exit code 2: they differ). Run it with
  the server stopped. An import takes a backup first and is all or nothing.

       aurora import-plan --url <base> --token-env <VAR> --project <KEY>
                     --out <bundle.json> [--allow-http] [--import-now <import flags>]

  Reads one project from an It's a Plan server (GET requests only) and writes an
  import bundle. The API key is read from the environment variable <VAR>. With
  --import-now the bundle is then imported, taking the flags of `aurora import`
  (see docs/import.md).

       aurora reset-password <user> [--db <path>] [--password-stdin]

  Sets a new password for a user straight in the data file and ends all of that
  user's sessions. Run it on the server machine with the server stopped. It asks
  for the password twice without showing it, or with --password-stdin reads one
  line from standard input. It refuses while the server holds the file and on a
  database that fails its integrity check (see docs/operations.md).";

/// How webhooks are sent. Every setting but the two switches is unset by
/// default (the defaults are in `crate::webhooks` and `aurora_store::webhooks`)
/// and is not in the usage text: `--allow-insecure-webhooks` /
/// `AURORA_ALLOW_INSECURE_WEBHOOKS`, `--webhook-allow-host` /
/// `AURORA_WEBHOOK_ALLOW_HOSTS`, `--webhook-timeout-secs` (1 to 120),
/// `--webhook-max-in-flight` (1 to 64), `--webhook-max-attempts` (1 to 20),
/// `--webhook-max-age-hours` (1 to 720), `--webhook-disable-after` (1 to
/// 10000) and `--webhook-retry-delays-ms` (comma separated, for tests),
/// each with an `AURORA_WEBHOOK_...` variable of the same name.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WebhookConfig {
    pub allow_insecure: bool,
    pub allow_hosts: Vec<String>,
    pub timeout: Option<Duration>,
    pub max_in_flight: Option<usize>,
    pub max_attempts: Option<u32>,
    pub max_age: Option<Duration>,
    pub disable_after: Option<i64>,
    pub retry_delays_ms: Option<Vec<u64>>,
}

impl WebhookConfig {
    pub fn url_policy(&self) -> aurora_store::webhooks::UrlPolicy {
        aurora_store::webhooks::UrlPolicy {
            allow_insecure: self.allow_insecure,
            allow_hosts: self.allow_hosts.clone(),
        }
    }

    /// Applies one setting by its flag name (`webhook-timeout-secs`, ...);
    /// the environment uses the same names in upper case.
    fn set(&mut self, name: &str, value: &str) -> Result<()> {
        match name {
            "webhook-allow-host" => {
                for host in value.split(',').map(str::trim).filter(|h| !h.is_empty()) {
                    self.allow_hosts.push(host.to_ascii_lowercase());
                }
            }
            "webhook-timeout-secs" => {
                self.timeout = Some(Duration::from_secs(
                    u64::try_from(parse_in_range(value, 1, 120)?).unwrap_or(10),
                ));
            }
            "webhook-max-in-flight" => {
                self.max_in_flight =
                    Some(usize::try_from(parse_in_range(value, 1, 64)?).unwrap_or(4));
            }
            "webhook-max-attempts" => {
                self.max_attempts = Some(u32::try_from(parse_in_range(value, 1, 20)?).unwrap_or(7));
            }
            "webhook-max-age-hours" => {
                self.max_age = Some(Duration::from_secs(
                    u64::try_from(parse_in_range(value, 1, 720)?).unwrap_or(24) * 3600,
                ));
            }
            "webhook-disable-after" => {
                self.disable_after = Some(parse_in_range(value, 1, 10_000)?);
            }
            "webhook-retry-delays-ms" => {
                let delays = value
                    .split(',')
                    .map(|part| {
                        part.trim()
                            .parse::<u64>()
                            .ok()
                            .filter(|n| (1..=86_400_000).contains(n))
                            .with_context(|| format!("{part:?} is not a number of milliseconds"))
                    })
                    .collect::<Result<Vec<_>>>()?;
                self.retry_delays_ms = Some(delays);
            }
            other => bail!("unknown webhook setting {other:?}"),
        }
        Ok(())
    }
}

/// The settings that take a value, so the flag and the environment share one list.
const WEBHOOK_SETTINGS: &[&str] = &[
    "webhook-allow-host",
    "webhook-timeout-secs",
    "webhook-max-in-flight",
    "webhook-max-attempts",
    "webhook-max-age-hours",
    "webhook-disable-after",
    "webhook-retry-delays-ms",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub db_path: PathBuf,
    pub host: IpAddr,
    pub port: u16,
    pub backup_dir: Option<PathBuf>,
    pub allow_unsafe_location: bool,
    /// How long request ids are remembered; `None` means 7 days. Not in the
    /// usage text: `--request-retention-days <n>` / `AURORA_REQUEST_RETENTION_DAYS`.
    pub request_retention: Option<Duration>,
    /// The base URL people reach the server at, without a trailing slash;
    /// used for absolute links in the first message of a run.
    pub public_url: Option<String>,
    /// The size cap of one run's transcript file in bytes; `None` means 8 MiB.
    /// Not in the usage text: `--transcript-max-bytes <n>` /
    /// `AURORA_TRANSCRIPT_MAX_BYTES`.
    pub transcript_max_bytes: Option<u64>,
    /// How many runs may go at once; `None` means 4. `--max-runs <n>` /
    /// `AURORA_MAX_RUNS`, 1 to 64.
    pub max_runs: Option<i64>,
    /// How many queued runs one agent may have; `None` means 20. Not in the
    /// usage text: `--max-queued-per-agent <n>` / `AURORA_MAX_QUEUED_PER_AGENT`,
    /// 0 to 1000 (0: nothing waits, a trigger over the limit is dropped).
    pub max_queued_per_agent: Option<i64>,
    /// How deep a chain of automations may go; `None` means 5. Not in the usage
    /// text: `--automation-max-depth <n>` / `AURORA_AUTOMATION_MAX_DEPTH`, 1 to 20.
    pub automation_max_depth: Option<i64>,
    /// How many times one automation rule may fire in a minute; `None` means 30.
    /// Not in the usage text: `--automation-per-minute <n>` /
    /// `AURORA_AUTOMATION_PER_MINUTE`, 1 to 1000.
    pub automation_per_minute: Option<i64>,
    /// A queued run that waited this long is canceled; `None` means never.
    /// Not in the usage text: `--max-queue-wait-secs <n>` /
    /// `AURORA_MAX_QUEUE_WAIT_SECS`, 0 (never) to 604800.
    pub max_queue_wait: Option<Duration>,
    /// How long to wait before restarting a run that hit the provider's usage
    /// limit when the provider gave no reset time; `None` means one hour.
    /// `AURORA_LIMIT_RETRY_WAIT_SECS`, 60 to 86400.
    pub limit_retry_wait: Option<Duration>,
    /// How many restarts in a row are tried then; `None` means 3.
    /// `AURORA_LIMIT_RETRIES`, 0 to 20.
    pub limit_retries: Option<i64>,
    /// Start a run that uses an agent context in a stable folder of its own
    /// under the data folder, because the agent program may keep its saved
    /// sessions per working folder. On unless `AURORA_CONTEXT_FOLDERS` is `0`
    /// or `false`.
    pub context_folders: bool,
    /// Take a full backup this often while the server runs; `None` means
    /// never. `--backup-every-hours <n>` / `AURORA_BACKUP_EVERY_HOURS`, 1 to 8760.
    pub backup_every: Option<Duration>,
    /// How many scheduled backups to keep; `None` means 14.
    /// `--backup-keep <n>` / `AURORA_BACKUP_KEEP`, 1 to 1000.
    pub backup_keep: Option<usize>,
    /// How often the restore drill runs; `None` means daily and zero means
    /// never. `--drill-every-hours <n>` / `AURORA_DRILL_EVERY_HOURS`, 0 to 8760.
    pub drill_every: Option<Duration>,
    /// What retention may trim; every limit is off unless set.
    /// `--retain-events-days <n>` / `AURORA_RETAIN_EVENTS_DAYS`,
    /// `--retain-transcripts-days <n>` / `AURORA_RETAIN_TRANSCRIPTS_DAYS`,
    /// `--retain-transcripts-mb <n>` / `AURORA_RETAIN_TRANSCRIPTS_MB`; the time
    /// between passes is `--retention-every-secs` (tests).
    pub retention: crate::retention::Policy,
    /// How webhooks are sent; see [`WebhookConfig`].
    pub webhooks: WebhookConfig,
    /// PEM certificate chain and private key; both or neither.
    /// `--tls-cert <file>` / `AURORA_TLS_CERT`, `--tls-key <file>` / `AURORA_TLS_KEY`.
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    /// Believe `X-Forwarded-For`. `--trust-proxy` / `AURORA_TRUST_PROXY=1`.
    pub trust_proxy: bool,
    /// The worker program offered for download; `None` is the file beside the
    /// server. `--worker-program` / `AURORA_WORKER_PROGRAM`.
    pub worker_program: Option<PathBuf>,
    /// The rate limits, see [`crate::shield`]; 0 turns one off.
    /// `--signin-failures-per-user`, `--signin-failures-per-address`,
    /// `--api-rate-per-key`, `--api-rate-per-address` and the matching
    /// `AURORA_SIGNIN_FAILURES_PER_USER` etc.
    pub limits: crate::shield::Limits,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            db_path: PathBuf::from("aurora.db"),
            host: IpAddr::from([127, 0, 0, 1]),
            port: 8787,
            backup_dir: None,
            allow_unsafe_location: false,
            request_retention: None,
            public_url: None,
            transcript_max_bytes: None,
            max_runs: None,
            max_queued_per_agent: None,
            automation_max_depth: None,
            automation_per_minute: None,
            max_queue_wait: None,
            limit_retry_wait: None,
            limit_retries: None,
            context_folders: true,
            backup_every: None,
            backup_keep: None,
            drill_every: None,
            retention: crate::retention::Policy::default(),
            webhooks: WebhookConfig::default(),
            tls_cert: None,
            tls_key: None,
            trust_proxy: false,
            worker_program: None,
            limits: crate::shield::Limits::default(),
        }
    }
}

/// What `aurora backup` was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupConfig {
    pub db_path: PathBuf,
    /// Where the backup folder is made; `None` means the default backup folder.
    pub to: Option<PathBuf>,
    /// Delete older backups beyond this many in the target folder afterwards.
    pub keep: Option<usize>,
}

/// What `aurora restore` was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreConfig {
    pub backup: PathBuf,
    pub db_path: PathBuf,
    /// Move files in the way aside instead of refusing.
    pub force: bool,
}

/// What `aurora recover` was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoverConfig {
    pub db_path: PathBuf,
    /// The folder holding the backups (or one backup); `None` means the
    /// default backup folder of `db_path`.
    pub from: Option<PathBuf>,
    pub force: bool,
}

/// What `aurora check` was asked to check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckConfig {
    pub db_path: PathBuf,
    pub json: bool,
}

/// What `aurora compact` was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactConfig {
    pub db_path: PathBuf,
    pub allow_unsafe_location: bool,
}

/// What `aurora reset-password` was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetConfig {
    pub db_path: PathBuf,
    pub user: String,
    pub password_stdin: bool,
    pub allow_unsafe_location: bool,
}

/// What the command line asked for.
// One value, made once at start-up: boxing `Config` would only add noise at every use.
#[allow(clippy::large_enum_variant)]
pub enum Command {
    Run(Config),
    Check(CheckConfig),
    ResetPassword(ResetConfig),
    Compact(CompactConfig),
    Import(crate::import::ImportConfig),
    ImportPlan(crate::import::plan::PlanConfig),
    Backup(BackupConfig),
    Restore(RestoreConfig),
    Recover(RecoverConfig),
    Service(crate::service::ServiceCommand),
    Help,
}

fn parse_backup(
    args: impl Iterator<Item = String>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Command> {
    let mut config = BackupConfig {
        db_path: env("AURORA_DB").map_or_else(|| Config::default().db_path, PathBuf::from),
        to: env("AURORA_BACKUP_DIR").map(PathBuf::from),
        keep: None,
    };
    let mut args = args;
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag.to_owned(), Some(value.to_owned())),
            None => (arg, None),
        };
        if matches!(flag.as_str(), "--help" | "-h") {
            return Ok(Command::Help);
        }
        if !matches!(flag.as_str(), "--db" | "--to" | "--keep") {
            bail!("unknown argument {flag:?} for `aurora backup`\n\n{USAGE}");
        }
        let Some(value) = inline.or_else(|| args.next()) else {
            bail!("{flag} needs a value");
        };
        match flag.as_str() {
            "--db" => config.db_path = PathBuf::from(value),
            "--to" => config.to = Some(PathBuf::from(value)),
            _ => config.keep = Some(parse_backup_keep(&value).context("--keep")?),
        }
    }
    Ok(Command::Backup(config))
}

fn parse_restore(
    args: impl Iterator<Item = String>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Command> {
    let mut db_path = env("AURORA_DB").map_or_else(|| Config::default().db_path, PathBuf::from);
    let mut backup = None;
    let mut force = false;
    let mut args = args;
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => {
                (flag.to_owned(), Some(value.to_owned()))
            }
            _ => (arg, None),
        };
        match (flag.as_str(), inline) {
            ("--help" | "-h", _) => return Ok(Command::Help),
            ("--force", None) => force = true,
            ("--db", inline) => {
                let Some(value) = inline.or_else(|| args.next()) else {
                    bail!("--db needs a value");
                };
                db_path = PathBuf::from(value);
            }
            (name, None) if !name.starts_with("--") => {
                if backup.replace(PathBuf::from(name)).is_some() {
                    bail!("`aurora restore` takes one backup folder\n\n{USAGE}");
                }
            }
            _ => bail!("unknown argument {flag:?} for `aurora restore`\n\n{USAGE}"),
        }
    }
    let Some(backup) = backup else {
        bail!("`aurora restore` needs the backup folder to restore\n\n{USAGE}");
    };
    Ok(Command::Restore(RestoreConfig {
        backup,
        db_path,
        force,
    }))
}

fn parse_recover(
    args: impl Iterator<Item = String>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Command> {
    let mut config = RecoverConfig {
        db_path: env("AURORA_DB").map_or_else(|| Config::default().db_path, PathBuf::from),
        from: env("AURORA_BACKUP_DIR").map(PathBuf::from),
        force: false,
    };
    let mut args = args;
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag.to_owned(), Some(value.to_owned())),
            None => (arg, None),
        };
        match (flag.as_str(), inline) {
            ("--help" | "-h", _) => return Ok(Command::Help),
            ("--force", None) => config.force = true,
            ("--db" | "--from", inline) => {
                let Some(value) = inline.or_else(|| args.next()) else {
                    bail!("{flag} needs a value");
                };
                if flag == "--db" {
                    config.db_path = PathBuf::from(value);
                } else {
                    config.from = Some(PathBuf::from(value));
                }
            }
            _ => bail!("unknown argument {flag:?} for `aurora recover`\n\n{USAGE}"),
        }
    }
    Ok(Command::Recover(config))
}

fn parse_backup_keep(v: &str) -> Result<usize> {
    v.trim()
        .parse::<usize>()
        .ok()
        .filter(|n| (1..=1000).contains(n))
        .with_context(|| format!("{v:?} is not a number from 1 to 1000"))
}

fn parse_backup_hours(v: &str) -> Result<Duration> {
    v.trim()
        .parse::<u64>()
        .ok()
        .filter(|n| (1..=8760).contains(n))
        .map(|h| Duration::from_secs(h * 3600))
        .with_context(|| format!("{v:?} is not a number of hours from 1 to 8760"))
}

/// `0` turns the drill off.
fn parse_drill_hours(v: &str) -> Result<Duration> {
    v.trim()
        .parse::<u64>()
        .ok()
        .filter(|n| *n <= 8760)
        .map(|h| Duration::from_secs(h * 3600))
        .with_context(|| format!("{v:?} is not a number of hours from 0 to 8760"))
}

/// For tests and tight schedules; not in the usage text.
fn parse_secs(v: &str) -> Result<Duration> {
    v.trim()
        .parse::<u64>()
        .ok()
        .filter(|n| (1..=31_536_000).contains(n))
        .map(Duration::from_secs)
        .with_context(|| format!("{v:?} is not a number of seconds from 1 to 31536000"))
}

fn parse_compact(
    args: impl Iterator<Item = String>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Command> {
    let mut db_path = env("AURORA_DB").map_or_else(|| Config::default().db_path, PathBuf::from);
    let mut allow_unsafe_location = matches!(
        env("AURORA_ALLOW_UNSAFE_LOCATION").as_deref(),
        Some("1" | "true")
    );
    let mut args = args;
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => {
                (flag.to_owned(), Some(value.to_owned()))
            }
            _ => (arg, None),
        };
        match (flag.as_str(), inline) {
            ("--help" | "-h", _) => return Ok(Command::Help),
            ("--allow-unsafe-location", None) => allow_unsafe_location = true,
            ("--db", inline) => {
                let Some(value) = inline.or_else(|| args.next()) else {
                    bail!("--db needs a value");
                };
                db_path = PathBuf::from(value);
            }
            _ => bail!(
                "unknown argument {flag:?} for `aurora compact`

{USAGE}"
            ),
        }
    }
    Ok(Command::Compact(CompactConfig {
        db_path,
        allow_unsafe_location,
    }))
}

fn parse_reset(
    args: impl Iterator<Item = String>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Command> {
    let mut db_path = env("AURORA_DB").map_or_else(|| Config::default().db_path, PathBuf::from);
    let mut allow_unsafe_location = matches!(
        env("AURORA_ALLOW_UNSAFE_LOCATION").as_deref(),
        Some("1" | "true")
    );
    let mut password_stdin = false;
    let mut user = None;
    let mut args = args;
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => {
                (flag.to_owned(), Some(value.to_owned()))
            }
            _ => (arg, None),
        };
        match (flag.as_str(), inline) {
            ("--help" | "-h", _) => return Ok(Command::Help),
            ("--password-stdin", None) => password_stdin = true,
            ("--allow-unsafe-location", None) => allow_unsafe_location = true,
            ("--db", inline) => {
                let Some(value) = inline.or_else(|| args.next()) else {
                    bail!("--db needs a value");
                };
                db_path = PathBuf::from(value);
            }
            (name, None) if !name.starts_with("--") => {
                if user.replace(name.to_owned()).is_some() {
                    bail!("`aurora reset-password` takes one user name\n\n{USAGE}");
                }
            }
            _ => bail!("unknown argument {flag:?} for `aurora reset-password`\n\n{USAGE}"),
        }
    }
    let Some(user) = user else {
        bail!("`aurora reset-password` needs the name of the user\n\n{USAGE}");
    };
    Ok(Command::ResetPassword(ResetConfig {
        db_path,
        user,
        password_stdin,
        allow_unsafe_location,
    }))
}

fn parse_check(
    args: impl Iterator<Item = String>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Command> {
    let mut check = CheckConfig {
        db_path: env("AURORA_DB").map_or_else(|| Config::default().db_path, PathBuf::from),
        json: false,
    };
    let mut args = args;
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag.to_owned(), Some(value.to_owned())),
            None => (arg, None),
        };
        match (flag.as_str(), inline) {
            ("--help" | "-h", _) => return Ok(Command::Help),
            ("--json", None) => check.json = true,
            ("--db", inline) => {
                let Some(value) = inline.or_else(|| args.next()) else {
                    bail!("--db needs a value");
                };
                check.db_path = PathBuf::from(value);
            }
            _ => bail!("unknown argument {flag:?} for `aurora check`\n\n{USAGE}"),
        }
    }
    Ok(Command::Check(check))
}

impl Config {
    /// `env` looks up an environment variable; `args` excludes the program name.
    pub fn parse(
        args: impl IntoIterator<Item = String>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Command> {
        let mut args = args.into_iter().peekable();
        if args.peek().is_some_and(|first| first == "service") {
            args.next();
            return crate::service::parse(args, env);
        }
        if args.peek().is_some_and(|first| first == "check") {
            args.next();
            return parse_check(args, env);
        }
        if args.peek().is_some_and(|first| first == "backup") {
            args.next();
            return parse_backup(args, env);
        }
        if args.peek().is_some_and(|first| first == "restore") {
            args.next();
            return parse_restore(args, env);
        }
        if args.peek().is_some_and(|first| first == "recover") {
            args.next();
            return parse_recover(args, env);
        }
        if args.peek().is_some_and(|first| first == "compact") {
            args.next();
            return parse_compact(args, env);
        }
        if args.peek().is_some_and(|first| first == "import") {
            args.next();
            return crate::import::parse(args, env);
        }
        if args.peek().is_some_and(|first| first == "import-plan") {
            args.next();
            return crate::import::plan::parse(args, env);
        }
        if args.peek().is_some_and(|first| first == "reset-password") {
            args.next();
            return parse_reset(args, env);
        }
        let mut config = Config::default();
        if let Some(v) = env("AURORA_DB") {
            config.db_path = PathBuf::from(v);
        }
        if let Some(v) = env("AURORA_HOST") {
            config.host = parse_host(&v).context("AURORA_HOST")?;
        }
        if let Some(v) = env("AURORA_PORT") {
            config.port = parse_port(&v).context("AURORA_PORT")?;
        }
        if let Some(v) = env("AURORA_BACKUP_DIR") {
            config.backup_dir = Some(PathBuf::from(v));
        }
        if let Some(v) = env("AURORA_ALLOW_UNSAFE_LOCATION") {
            config.allow_unsafe_location = matches!(v.as_str(), "1" | "true");
        }
        if let Some(v) = env("AURORA_REQUEST_RETENTION_DAYS") {
            config.request_retention =
                Some(parse_days(&v).context("AURORA_REQUEST_RETENTION_DAYS")?);
        }

        if let Some(v) = env("AURORA_PUBLIC_URL") {
            config.public_url = Some(parse_public_url(&v).context("AURORA_PUBLIC_URL")?);
        }
        if let Some(v) = env("AURORA_TRANSCRIPT_MAX_BYTES") {
            config.transcript_max_bytes =
                Some(parse_transcript_cap(&v).context("AURORA_TRANSCRIPT_MAX_BYTES")?);
        }
        if let Some(v) = env("AURORA_MAX_RUNS") {
            config.max_runs = Some(parse_max_runs(&v).context("AURORA_MAX_RUNS")?);
        }
        if let Some(v) = env("AURORA_MAX_QUEUED_PER_AGENT") {
            config.max_queued_per_agent =
                Some(parse_max_queued(&v).context("AURORA_MAX_QUEUED_PER_AGENT")?);
        }
        if let Some(v) = env("AURORA_AUTOMATION_MAX_DEPTH") {
            config.automation_max_depth =
                Some(parse_in_range(&v, 1, 20).context("AURORA_AUTOMATION_MAX_DEPTH")?);
        }
        if let Some(v) = env("AURORA_AUTOMATION_PER_MINUTE") {
            config.automation_per_minute =
                Some(parse_in_range(&v, 1, 1000).context("AURORA_AUTOMATION_PER_MINUTE")?);
        }
        if let Some(v) = env("AURORA_BACKUP_EVERY_HOURS") {
            config.backup_every =
                Some(parse_backup_hours(&v).context("AURORA_BACKUP_EVERY_HOURS")?);
        }
        if let Some(v) = env("AURORA_BACKUP_KEEP") {
            config.backup_keep = Some(parse_backup_keep(&v).context("AURORA_BACKUP_KEEP")?);
        }
        if let Some(v) = env("AURORA_BACKUP_EVERY_SECS") {
            config.backup_every = Some(parse_secs(&v).context("AURORA_BACKUP_EVERY_SECS")?);
        }
        if let Some(v) = env("AURORA_DRILL_EVERY_HOURS") {
            config.drill_every = Some(parse_drill_hours(&v).context("AURORA_DRILL_EVERY_HOURS")?);
        }
        if let Some(v) = env("AURORA_DRILL_EVERY_SECS") {
            config.drill_every = Some(parse_secs(&v).context("AURORA_DRILL_EVERY_SECS")?);
        }
        if let Some(v) = env("AURORA_RETAIN_EVENTS_DAYS") {
            config.retention.events_max_age =
                Some(parse_days(&v).context("AURORA_RETAIN_EVENTS_DAYS")?);
        }
        if let Some(v) = env("AURORA_RETAIN_TRANSCRIPTS_DAYS") {
            config.retention.transcripts_max_age =
                Some(parse_days(&v).context("AURORA_RETAIN_TRANSCRIPTS_DAYS")?);
        }
        if let Some(v) = env("AURORA_RETAIN_TRANSCRIPTS_MB") {
            config.retention.transcripts_max_bytes =
                Some(parse_megabytes(&v).context("AURORA_RETAIN_TRANSCRIPTS_MB")?);
        }
        if let Some(v) = env("AURORA_RETAIN_WEBHOOK_LOG_DAYS") {
            config.retention.webhook_log_max_age =
                Some(parse_days(&v).context("AURORA_RETAIN_WEBHOOK_LOG_DAYS")?);
        }
        if let Some(v) = env("AURORA_ALLOW_INSECURE_WEBHOOKS") {
            config.webhooks.allow_insecure = matches!(v.as_str(), "1" | "true");
        }
        if let Some(v) = env("AURORA_WEBHOOK_ALLOW_HOSTS") {
            config
                .webhooks
                .set("webhook-allow-host", &v)
                .context("AURORA_WEBHOOK_ALLOW_HOSTS")?;
        }
        for name in WEBHOOK_SETTINGS
            .iter()
            .filter(|name| **name != "webhook-allow-host")
        {
            let var = format!("AURORA_{}", name.to_uppercase().replace('-', "_"));
            if let Some(v) = env(&var) {
                config.webhooks.set(name, &v).context(var)?;
            }
        }
        if let Some(v) = env("AURORA_MAX_QUEUE_WAIT_SECS") {
            config.max_queue_wait = parse_queue_wait(&v).context("AURORA_MAX_QUEUE_WAIT_SECS")?;
        }
        if let Some(v) = env("AURORA_LIMIT_RETRY_WAIT_SECS") {
            let secs: u64 = v
                .trim()
                .parse()
                .ok()
                .filter(|n| (60..=86_400).contains(n))
                .with_context(|| {
                    format!("AURORA_LIMIT_RETRY_WAIT_SECS: {v:?} is not a number from 60 to 86400")
                })?;
            config.limit_retry_wait = Some(Duration::from_secs(secs));
        }
        if let Some(v) = env("AURORA_LIMIT_RETRIES") {
            let tries: i64 = v
                .trim()
                .parse()
                .ok()
                .filter(|n| (0..=20).contains(n))
                .with_context(|| {
                    format!("AURORA_LIMIT_RETRIES: {v:?} is not a number from 0 to 20")
                })?;
            config.limit_retries = Some(tries);
        }
        if let Some(v) = env("AURORA_CONTEXT_FOLDERS") {
            config.context_folders = !matches!(v.trim(), "0" | "false");
        }
        if let Some(v) = env("AURORA_TLS_CERT") {
            config.tls_cert = Some(PathBuf::from(v));
        }
        if let Some(v) = env("AURORA_TLS_KEY") {
            config.tls_key = Some(PathBuf::from(v));
        }
        if let Some(v) = env("AURORA_WORKER_PROGRAM") {
            config.worker_program = Some(PathBuf::from(v));
        }
        if let Some(v) = env("AURORA_TRUST_PROXY") {
            config.trust_proxy = matches!(v.as_str(), "1" | "true");
        }
        if let Some(v) = env("AURORA_SIGNIN_FAILURES_PER_USER") {
            config.limits.signin_per_user =
                parse_limit(&v).context("AURORA_SIGNIN_FAILURES_PER_USER")?;
        }
        if let Some(v) = env("AURORA_SIGNIN_FAILURES_PER_ADDRESS") {
            config.limits.signin_per_address =
                parse_limit(&v).context("AURORA_SIGNIN_FAILURES_PER_ADDRESS")?;
        }
        if let Some(v) = env("AURORA_API_RATE_PER_KEY") {
            config.limits.api_per_key = parse_limit(&v).context("AURORA_API_RATE_PER_KEY")?;
        }
        if let Some(v) = env("AURORA_API_RATE_PER_ADDRESS") {
            config.limits.api_per_address =
                parse_limit(&v).context("AURORA_API_RATE_PER_ADDRESS")?;
        }

        while let Some(arg) = args.next() {
            let (flag, inline) = match arg.split_once('=') {
                Some((flag, value)) => (flag.to_owned(), Some(value.to_owned())),
                None => (arg, None),
            };
            if flag == "--help" || flag == "-h" {
                return Ok(Command::Help);
            }
            if flag == "--allow-unsafe-location" && inline.is_none() {
                config.allow_unsafe_location = true;
                continue;
            }
            if flag == "--trust-proxy" && inline.is_none() {
                config.trust_proxy = true;
                continue;
            }
            if flag == "--allow-insecure-webhooks" && inline.is_none() {
                config.webhooks.allow_insecure = true;
                continue;
            }
            if let Some(name) = flag
                .strip_prefix("--")
                .filter(|name| WEBHOOK_SETTINGS.contains(name))
            {
                let Some(value) = inline.or_else(|| args.next()) else {
                    bail!("{flag} needs a value");
                };
                config.webhooks.set(name, &value).context(flag.clone())?;
                continue;
            }
            if !matches!(
                flag.as_str(),
                "--db"
                    | "--host"
                    | "--port"
                    | "--backup-dir"
                    | "--request-retention-days"
                    | "--public-url"
                    | "--transcript-max-bytes"
                    | "--max-runs"
                    | "--max-queued-per-agent"
                    | "--automation-max-depth"
                    | "--automation-per-minute"
                    | "--max-queue-wait-secs"
                    | "--backup-every-hours"
                    | "--backup-keep"
                    | "--backup-every-secs"
                    | "--drill-every-hours"
                    | "--drill-every-secs"
                    | "--retain-events-days"
                    | "--retain-transcripts-days"
                    | "--retain-transcripts-mb"
                    | "--retain-webhook-log-days"
                    | "--retention-every-secs"
                    | "--tls-cert"
                    | "--worker-program"
                    | "--tls-key"
                    | "--signin-failures-per-user"
                    | "--signin-failures-per-address"
                    | "--api-rate-per-key"
                    | "--api-rate-per-address"
            ) {
                bail!("unknown argument {flag:?}\n\n{USAGE}");
            }
            let Some(value) = inline.or_else(|| args.next()) else {
                bail!("{flag} needs a value");
            };
            match flag.as_str() {
                "--db" => config.db_path = PathBuf::from(value),
                "--host" => config.host = parse_host(&value).context("--host")?,
                "--backup-dir" => config.backup_dir = Some(PathBuf::from(value)),
                "--public-url" => {
                    config.public_url = Some(parse_public_url(&value).context("--public-url")?);
                }
                "--request-retention-days" => {
                    config.request_retention =
                        Some(parse_days(&value).context("--request-retention-days")?);
                }
                "--transcript-max-bytes" => {
                    config.transcript_max_bytes =
                        Some(parse_transcript_cap(&value).context("--transcript-max-bytes")?);
                }
                "--max-runs" => {
                    config.max_runs = Some(parse_max_runs(&value).context("--max-runs")?);
                }
                "--max-queued-per-agent" => {
                    config.max_queued_per_agent =
                        Some(parse_max_queued(&value).context("--max-queued-per-agent")?);
                }
                "--automation-max-depth" => {
                    config.automation_max_depth =
                        Some(parse_in_range(&value, 1, 20).context("--automation-max-depth")?);
                }
                "--automation-per-minute" => {
                    config.automation_per_minute =
                        Some(parse_in_range(&value, 1, 1000).context("--automation-per-minute")?);
                }
                "--backup-every-hours" => {
                    config.backup_every =
                        Some(parse_backup_hours(&value).context("--backup-every-hours")?);
                }
                "--backup-keep" => {
                    config.backup_keep = Some(parse_backup_keep(&value).context("--backup-keep")?);
                }
                "--backup-every-secs" => {
                    config.backup_every = Some(parse_secs(&value).context("--backup-every-secs")?);
                }
                "--drill-every-hours" => {
                    config.drill_every =
                        Some(parse_drill_hours(&value).context("--drill-every-hours")?);
                }
                "--drill-every-secs" => {
                    config.drill_every = Some(parse_secs(&value).context("--drill-every-secs")?);
                }
                "--retain-events-days" => {
                    config.retention.events_max_age =
                        Some(parse_days(&value).context("--retain-events-days")?);
                }
                "--retain-transcripts-days" => {
                    config.retention.transcripts_max_age =
                        Some(parse_days(&value).context("--retain-transcripts-days")?);
                }
                "--retain-transcripts-mb" => {
                    config.retention.transcripts_max_bytes =
                        Some(parse_megabytes(&value).context("--retain-transcripts-mb")?);
                }
                "--retain-webhook-log-days" => {
                    config.retention.webhook_log_max_age =
                        Some(parse_days(&value).context("--retain-webhook-log-days")?);
                }
                "--retention-every-secs" => {
                    config.retention.every =
                        Some(parse_secs(&value).context("--retention-every-secs")?);
                }
                "--max-queue-wait-secs" => {
                    config.max_queue_wait =
                        parse_queue_wait(&value).context("--max-queue-wait-secs")?;
                }
                "--worker-program" => config.worker_program = Some(PathBuf::from(value)),
                "--tls-cert" => config.tls_cert = Some(PathBuf::from(value)),
                "--tls-key" => config.tls_key = Some(PathBuf::from(value)),
                "--signin-failures-per-user" => {
                    config.limits.signin_per_user =
                        parse_limit(&value).context("--signin-failures-per-user")?;
                }
                "--signin-failures-per-address" => {
                    config.limits.signin_per_address =
                        parse_limit(&value).context("--signin-failures-per-address")?;
                }
                "--api-rate-per-key" => {
                    config.limits.api_per_key =
                        parse_limit(&value).context("--api-rate-per-key")?;
                }
                "--api-rate-per-address" => {
                    config.limits.api_per_address =
                        parse_limit(&value).context("--api-rate-per-address")?;
                }
                _ => config.port = parse_port(&value).context("--port")?,
            }
        }
        if config.tls_cert.is_some() != config.tls_key.is_some() {
            bail!("--tls-cert and --tls-key must be given together");
        }
        Ok(Command::Run(config))
    }
}

fn parse_host(v: &str) -> Result<IpAddr> {
    v.parse()
        .with_context(|| format!("{v:?} is not an IP address"))
}

fn parse_limit(v: &str) -> Result<u32> {
    v.trim()
        .parse::<u32>()
        .ok()
        .filter(|n| *n <= 1_000_000)
        .with_context(|| format!("{v:?} is not a number from 0 to 1000000"))
}

fn parse_public_url(v: &str) -> Result<String> {
    aurora_store::normalize_public_url(v)
        .map_err(|why| anyhow::anyhow!("{v:?} is not a usable base URL: {why}"))
}

fn parse_megabytes(v: &str) -> Result<u64> {
    v.trim()
        .parse::<u64>()
        .ok()
        .filter(|mb| (1..=16_777_216).contains(mb))
        .map(|mb| mb * 1024 * 1024)
        .with_context(|| format!("{v:?} is not a number of megabytes from 1 to 16777216"))
}

fn parse_days(v: &str) -> Result<Duration> {
    let days: u64 = v
        .parse()
        .ok()
        .filter(|days| (1..=3650).contains(days))
        .with_context(|| format!("{v:?} is not a number of days from 1 to 3650"))?;
    Ok(Duration::from_secs(days * 24 * 60 * 60))
}

fn parse_transcript_cap(v: &str) -> Result<u64> {
    let (min, max) = (
        crate::transcript::MIN_MAX_BYTES,
        crate::transcript::LARGEST_MAX_BYTES,
    );
    v.trim()
        .parse::<u64>()
        .ok()
        .filter(|bytes| (min..=max).contains(bytes))
        .with_context(|| format!("{v:?} is not a number of bytes from {min} to {max}"))
}

fn parse_max_runs(v: &str) -> Result<i64> {
    v.trim()
        .parse::<i64>()
        .ok()
        .filter(|n| (1..=64).contains(n))
        .with_context(|| format!("{v:?} is not a number from 1 to 64"))
}

fn parse_in_range(v: &str, low: i64, high: i64) -> Result<i64> {
    v.trim()
        .parse::<i64>()
        .ok()
        .filter(|n| (low..=high).contains(n))
        .with_context(|| format!("{v:?} is not a number from {low} to {high}"))
}

fn parse_max_queued(v: &str) -> Result<i64> {
    v.trim()
        .parse::<i64>()
        .ok()
        .filter(|n| (0..=1000).contains(n))
        .with_context(|| format!("{v:?} is not a number from 0 to 1000"))
}

/// `0` means never.
fn parse_queue_wait(v: &str) -> Result<Option<Duration>> {
    let secs: u64 = v
        .trim()
        .parse()
        .ok()
        .filter(|n| *n <= 604_800)
        .with_context(|| format!("{v:?} is not a number of seconds from 0 to 604800"))?;
    Ok((secs > 0).then(|| Duration::from_secs(secs)))
}

fn parse_port(v: &str) -> Result<u16> {
    v.parse()
        .with_context(|| format!("{v:?} is not a port number"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str], env: &[(&str, &str)]) -> Result<Config> {
        let env: Vec<(String, String)> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let lookup = move |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        match Config::parse(args.iter().map(|s| s.to_string()), lookup)? {
            Command::Run(c) => Ok(c),
            Command::Check(_) => bail!("check"),
            Command::ResetPassword(_) => bail!("reset-password"),
            Command::Compact(_) => bail!("compact"),
            Command::Import(_) => bail!("import"),
            Command::ImportPlan(_) => bail!("import-plan"),
            Command::Backup(_) => bail!("backup"),
            Command::Restore(_) => bail!("restore"),
            Command::Recover(_) => bail!("recover"),
            Command::Service(_) => bail!("service"),
            Command::Help => bail!("help"),
        }
    }

    fn check(args: &[&str], env: &[(&str, &str)]) -> Result<CheckConfig> {
        let env: Vec<(String, String)> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let lookup = move |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        match Config::parse(args.iter().map(|s| s.to_string()), lookup)? {
            Command::Check(c) => Ok(c),
            _ => bail!("not a check"),
        }
    }

    #[test]
    fn backup_commands_and_schedule_options_parse() {
        let parse = |args: &[&str]| Config::parse(args.iter().map(|s| s.to_string()), |_| None);
        let Ok(Command::Backup(b)) = parse(&["backup", "--db", "x.db", "--to", "t", "--keep=5"])
        else {
            panic!("not a backup");
        };
        assert_eq!((b.to, b.keep), (Some(PathBuf::from("t")), Some(5)));
        assert!(parse(&["backup", "--keep", "0"]).is_err());
        let Ok(Command::Restore(r)) = parse(&["restore", "b", "--db", "y.db"]) else {
            panic!("not a restore");
        };
        assert_eq!(
            (r.backup, r.db_path),
            (PathBuf::from("b"), PathBuf::from("y.db"))
        );
        assert!(parse(&["restore"]).is_err());
        let c = run(&["--backup-every-hours", "6", "--backup-keep", "3"], &[]).unwrap();
        assert_eq!(c.backup_every, Some(Duration::from_secs(6 * 3600)));
        assert_eq!(c.backup_keep, Some(3));
        assert!(run(&["--backup-every-hours", "0"], &[]).is_err());
    }

    #[test]
    fn recover_force_and_drill_options_parse() {
        let parse = |args: &[&str]| Config::parse(args.iter().map(|s| s.to_string()), |_| None);
        let Ok(Command::Recover(r)) = parse(&["recover", "--db", "x.db", "--from=b", "--force"])
        else {
            panic!("not a recover");
        };
        assert_eq!(
            (r.db_path, r.from, r.force),
            (PathBuf::from("x.db"), Some(PathBuf::from("b")), true)
        );
        let Ok(Command::Recover(r)) = parse(&["recover"]) else {
            panic!("not a recover");
        };
        assert_eq!((r.from, r.force), (None, false));
        assert!(parse(&["recover", "extra"]).is_err());
        let Ok(Command::Restore(r)) = parse(&["restore", "b", "--force"]) else {
            panic!("not a restore");
        };
        assert!(r.force);

        let c = run(&["--drill-every-hours", "0"], &[]).unwrap();
        assert_eq!(c.drill_every, Some(Duration::ZERO));
        let c = run(&[], &[("AURORA_DRILL_EVERY_HOURS", "6")]).unwrap();
        assert_eq!(c.drill_every, Some(Duration::from_secs(6 * 3600)));
        assert_eq!(run(&[], &[]).unwrap().drill_every, None);
        assert!(run(&["--drill-every-hours", "9000"], &[]).is_err());
        let c = run(
            &["--backup-every-secs", "2", "--drill-every-secs", "1"],
            &[],
        )
        .unwrap();
        assert_eq!(c.backup_every, Some(Duration::from_secs(2)));
        assert_eq!(c.drill_every, Some(Duration::from_secs(1)));
        assert!(run(&["--backup-every-secs", "0"], &[]).is_err());
    }

    #[test]
    fn check_takes_a_database_and_a_json_flag() {
        let c = check(&["check", "--db", "x.db", "--json"], &[]).unwrap();
        assert_eq!((c.db_path, c.json), (PathBuf::from("x.db"), true));
        let c = check(&["check"], &[("AURORA_DB", "e.db")]).unwrap();
        assert_eq!((c.db_path, c.json), (PathBuf::from("e.db"), false));
        let c = check(&["check", "--db=y.db"], &[("AURORA_DB", "e.db")]).unwrap();
        assert_eq!(c.db_path, PathBuf::from("y.db"));
        assert!(check(&["check", "--port", "1"], &[]).is_err());
        assert!(check(&["check", "--db"], &[]).is_err());
    }

    fn reset(args: &[&str], env: &[(&str, &str)]) -> Result<ResetConfig> {
        let env: Vec<(String, String)> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let lookup = move |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        match Config::parse(args.iter().map(|s| s.to_string()), lookup)? {
            Command::ResetPassword(c) => Ok(c),
            _ => bail!("not a reset"),
        }
    }

    #[test]
    fn retention_is_off_by_default_and_each_limit_is_set_by_flag_or_environment() {
        assert!(run(&[], &[]).unwrap().retention.is_off());
        let c = run(
            &[
                "--retain-events-days",
                "30",
                "--retain-transcripts-days=7",
                "--retain-transcripts-mb",
                "512",
            ],
            &[],
        )
        .unwrap();
        assert_eq!(
            c.retention.events_max_age,
            Some(Duration::from_secs(30 * 86400))
        );
        assert_eq!(
            c.retention.transcripts_max_age,
            Some(Duration::from_secs(7 * 86400))
        );
        assert_eq!(c.retention.transcripts_max_bytes, Some(512 * 1024 * 1024));
        let c = run(&[], &[("AURORA_RETAIN_TRANSCRIPTS_MB", "1")]).unwrap();
        assert_eq!(c.retention.transcripts_max_bytes, Some(1024 * 1024));
        assert!(run(&["--retain-events-days", "0"], &[]).is_err());
        assert!(run(&["--retain-transcripts-mb", "x"], &[]).is_err());
    }

    #[test]
    fn compact_takes_a_database_and_nothing_else() {
        let parse = |args: &[&str]| Config::parse(args.iter().map(|s| s.to_string()), |_| None);
        match parse(&["compact", "--db", "x.db"]).unwrap() {
            Command::Compact(c) => assert_eq!(c.db_path, PathBuf::from("x.db")),
            _ => panic!("not compact"),
        }
        assert!(parse(&["compact", "extra"]).is_err());
    }

    #[test]
    fn reset_password_takes_one_user_a_database_and_flags() {
        let c = reset(&["reset-password", "Ada"], &[]).unwrap();
        assert_eq!(c.user, "Ada");
        assert_eq!(c.db_path, PathBuf::from("aurora.db"));
        assert!(!c.password_stdin && !c.allow_unsafe_location);
        let c = reset(
            &[
                "reset-password",
                "--db=x.db",
                "Ada Lovelace",
                "--password-stdin",
            ],
            &[("AURORA_DB", "e.db")],
        )
        .unwrap();
        assert_eq!(c.user, "Ada Lovelace");
        assert_eq!(c.db_path, PathBuf::from("x.db"));
        assert!(c.password_stdin);
        let c = reset(&["reset-password", "Ada"], &[("AURORA_DB", "e.db")]).unwrap();
        assert_eq!(c.db_path, PathBuf::from("e.db"));
        assert!(reset(&["reset-password"], &[]).is_err());
        assert!(reset(&["reset-password", "a", "b"], &[]).is_err());
        assert!(reset(&["reset-password", "a", "--port", "1"], &[]).is_err());
        assert!(reset(&["reset-password", "a", "--db"], &[]).is_err());
    }

    #[test]
    fn defaults() {
        assert_eq!(run(&[], &[]).unwrap(), Config::default());
    }

    #[test]
    fn flags_override_env() {
        let c = run(
            &["--port", "9000", "--db=x.db"],
            &[("AURORA_PORT", "1"), ("AURORA_DB", "y.db")],
        )
        .unwrap();
        assert_eq!((c.port, c.db_path), (9000, PathBuf::from("x.db")));
    }

    #[test]
    fn backup_dir_and_unsafe_location_options() {
        let c = run(&["--backup-dir", "b", "--allow-unsafe-location"], &[]).unwrap();
        assert_eq!(c.backup_dir, Some(PathBuf::from("b")));
        assert!(c.allow_unsafe_location);
        let c = run(
            &[],
            &[
                ("AURORA_BACKUP_DIR", "e"),
                ("AURORA_ALLOW_UNSAFE_LOCATION", "1"),
            ],
        )
        .unwrap();
        assert_eq!(c.backup_dir, Some(PathBuf::from("e")));
        assert!(c.allow_unsafe_location);
    }

    #[test]
    fn request_retention_is_set_in_days() {
        let week = Duration::from_secs(7 * 24 * 60 * 60);
        assert_eq!(run(&[], &[]).unwrap().request_retention, None);
        let c = run(&["--request-retention-days", "7"], &[]).unwrap();
        assert_eq!(c.request_retention, Some(week));
        let c = run(&[], &[("AURORA_REQUEST_RETENTION_DAYS", "1")]).unwrap();
        assert_eq!(c.request_retention, Some(Duration::from_secs(86_400)));
        assert!(run(&["--request-retention-days", "0"], &[]).is_err());
        assert!(run(&[], &[("AURORA_REQUEST_RETENTION_DAYS", "x")]).is_err());
    }

    #[test]
    fn the_transcript_cap_is_a_checked_number_of_bytes() {
        assert_eq!(run(&[], &[]).unwrap().transcript_max_bytes, None);
        let c = run(&[], &[("AURORA_TRANSCRIPT_MAX_BYTES", "4096")]).unwrap();
        assert_eq!(c.transcript_max_bytes, Some(4096));
        let c = run(
            &["--transcript-max-bytes=2048"],
            &[("AURORA_TRANSCRIPT_MAX_BYTES", "4096")],
        )
        .unwrap();
        assert_eq!(c.transcript_max_bytes, Some(2048));
        assert!(run(&["--transcript-max-bytes", "10"], &[]).is_err());
        assert!(run(&["--transcript-max-bytes", "x"], &[]).is_err());
        assert!(run(&[], &[("AURORA_TRANSCRIPT_MAX_BYTES", "99999999999")]).is_err());
        assert!(run(&["--transcript-max-bytes"], &[]).is_err());
    }

    #[test]
    fn the_run_limits_are_checked_numbers() {
        let c = run(&[], &[]).unwrap();
        assert_eq!(
            (c.max_runs, c.max_queued_per_agent, c.max_queue_wait),
            (None, None, None)
        );
        let c = run(&[], &[("AURORA_MAX_RUNS", "7")]).unwrap();
        assert_eq!(c.max_runs, Some(7));
        let c = run(&["--max-runs=2"], &[("AURORA_MAX_RUNS", "7")]).unwrap();
        assert_eq!(c.max_runs, Some(2), "a flag wins over the environment");
        let c = run(&["--max-runs", "64"], &[]).unwrap();
        assert_eq!(c.max_runs, Some(64));
        for bad in ["0", "65", "-1", "x", "", "1.5"] {
            assert!(run(&["--max-runs", bad], &[]).is_err(), "{bad:?}");
            assert!(run(&[], &[("AURORA_MAX_RUNS", bad)]).is_err(), "{bad:?}");
        }
        assert!(run(&["--max-runs"], &[]).is_err());

        let c = run(&[], &[("AURORA_MAX_QUEUED_PER_AGENT", "0")]).unwrap();
        assert_eq!(c.max_queued_per_agent, Some(0));
        let c = run(&["--max-queued-per-agent", "1000"], &[]).unwrap();
        assert_eq!(c.max_queued_per_agent, Some(1000));
        assert!(run(&["--max-queued-per-agent", "1001"], &[]).is_err());
        assert!(run(&[], &[("AURORA_MAX_QUEUED_PER_AGENT", "-1")]).is_err());

        let c = run(&[], &[("AURORA_MAX_QUEUE_WAIT_SECS", "90")]).unwrap();
        assert_eq!(c.max_queue_wait, Some(Duration::from_secs(90)));
        let c = run(&["--max-queue-wait-secs", "0"], &[]).unwrap();
        assert_eq!(c.max_queue_wait, None, "0 means never");
        assert!(run(&["--max-queue-wait-secs", "604801"], &[]).is_err());
        assert!(run(&[], &[("AURORA_MAX_QUEUE_WAIT_SECS", "soon")]).is_err());
    }

    #[test]
    fn the_automation_limits_default_to_unset_and_are_checked() {
        let c = run(&[], &[]).unwrap();
        assert_eq!(
            (c.automation_max_depth, c.automation_per_minute),
            (None, None)
        );
        let c = run(
            &[],
            &[
                ("AURORA_AUTOMATION_MAX_DEPTH", "7"),
                ("AURORA_AUTOMATION_PER_MINUTE", "100"),
            ],
        )
        .unwrap();
        assert_eq!(c.automation_max_depth, Some(7));
        assert_eq!(c.automation_per_minute, Some(100));
        let c = run(
            &["--automation-max-depth=2", "--automation-per-minute", "1"],
            &[("AURORA_AUTOMATION_MAX_DEPTH", "7")],
        )
        .unwrap();
        assert_eq!(c.automation_max_depth, Some(2), "a flag wins");
        assert_eq!(c.automation_per_minute, Some(1));
        for bad in ["0", "21", "-1", "deep", ""] {
            assert!(
                run(&["--automation-max-depth", bad], &[]).is_err(),
                "{bad:?}"
            );
            assert!(
                run(&[], &[("AURORA_AUTOMATION_MAX_DEPTH", bad)]).is_err(),
                "{bad:?}"
            );
        }
        for bad in ["0", "1001", "often"] {
            assert!(
                run(&["--automation-per-minute", bad], &[]).is_err(),
                "{bad:?}"
            );
            assert!(
                run(&[], &[("AURORA_AUTOMATION_PER_MINUTE", bad)]).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn public_url_is_checked_and_trimmed() {
        assert_eq!(run(&[], &[]).unwrap().public_url, None);
        let c = run(&["--public-url", "https://aurora.example.com/"], &[]).unwrap();
        assert_eq!(c.public_url.as_deref(), Some("https://aurora.example.com"));
        let c = run(&[], &[("AURORA_PUBLIC_URL", "http://10.0.0.5:8787")]).unwrap();
        assert_eq!(c.public_url.as_deref(), Some("http://10.0.0.5:8787"));
        let c = run(
            &["--public-url=http://a.example"],
            &[("AURORA_PUBLIC_URL", "http://b.example")],
        )
        .unwrap();
        assert_eq!(c.public_url.as_deref(), Some("http://a.example"));
        assert!(run(&["--public-url", "ftp://x"], &[]).is_err());
        assert!(run(&["--public-url", "not a url"], &[]).is_err());
        assert!(run(&["--public-url"], &[]).is_err());
        assert!(run(&[], &[("AURORA_PUBLIC_URL", "localhost:1")]).is_err());
    }

    #[test]
    fn bad_values_are_errors() {
        assert!(run(&["--port", "nope"], &[]).is_err());
        assert!(run(&["--bogus"], &[]).is_err());
        assert!(run(&["--port"], &[]).is_err());
        assert!(run(&[], &[("AURORA_HOST", "not-an-ip")]).is_err());
    }
}
