use std::process::ExitCode;

use anyhow::{Context, Result};
use aurora::config::{Command, Config, USAGE};
use aurora_store::{OpenOptions, Store};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let command = match Config::parse(std::env::args().skip(1), |k| std::env::var(k).ok()) {
        Ok(command) => command,
        Err(err) => {
            eprintln!("aurora: {err:#}");
            return ExitCode::FAILURE;
        }
    };
    let config = match command {
        Command::Run(config) => config,
        Command::Check(check) => return aurora::check::run(&check),
        Command::Compact(compact) => return aurora::compact::run(&compact).await,
        Command::ResetPassword(reset) => return aurora::passwd::run(&reset).await,
        Command::Backup(backup) => return aurora::backups::run_backup(&backup),
        Command::Restore(restore) => return aurora::backups::run_restore(&restore),
        Command::Recover(recover) => return aurora::backups::run_recover(&recover),
        Command::Help => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
    };
    match run(config).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("aurora: {err:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(config: Config) -> Result<()> {
    let options = OpenOptions {
        backup_dir: config.backup_dir.clone(),
        allow_unsafe_location: config.allow_unsafe_location,
        request_retention: config.request_retention,
        public_url: config.public_url.clone(),
    };
    // Before the database is opened: a bad certificate must stop start-up first.
    let security = aurora::Security::from_config(&config).context("TLS certificate")?;
    let store = Store::open_with(&config.db_path, &options)?;
    let report = store.open_report();
    tracing::info!(
        path = %config.db_path.display(),
        schema_version = store.schema_version(),
        integrity_check = report.integrity_check.name(),
        unclean_shutdown = report.unclean_shutdown,
        backup_dir = %report.backup_dir.display(),
        "database ready"
    );

    // Registered before the server starts answering so an early signal is not lost.
    let signal = aurora::shutdown_signal();
    let listener = match TcpListener::bind((config.host, config.port)).await {
        Ok(listener) => listener,
        Err(err) => {
            store.close().await;
            return Err(err).with_context(|| format!("binding {}:{}", config.host, config.port));
        }
    };
    tracing::info!(
        addr = %listener.local_addr()?,
        tls = security.tls.is_some(),
        secure_cookies = security.settings.secure_cookies,
        "listening"
    );

    // Reconciles runs a crash left active, then starts the dispatcher; its
    // shutdown (kill children, mark runs interrupted) is a hook of `serve_with`.
    let defaults = aurora::runner::RunnerOptions::default();
    let runner_options = aurora::runner::RunnerOptions {
        max_runs: config.max_runs.unwrap_or(defaults.max_runs),
        max_queued_per_agent: config
            .max_queued_per_agent
            .unwrap_or(defaults.max_queued_per_agent),
        max_queue_wait: config.max_queue_wait,
        ..defaults
    };
    let mut runner_config =
        aurora::runner::RunnerConfig::for_server(&store, listener.local_addr()?, runner_options);
    if let Some(cap) = config.transcript_max_bytes {
        runner_config.transcript_max_bytes = cap;
    }
    let runner = match aurora::Runner::start(store.clone(), runner_config).await {
        Ok(runner) => runner,
        Err(err) => {
            store.close().await;
            return Err(err).context("starting the runner");
        }
    };
    let mut hooks = aurora::ShutdownHooks::new();
    let schedule = config.backup_every.map(|every| {
        aurora::backups::spawn_schedule(
            store.clone(),
            config.db_path.clone(),
            store.backup_dir().to_path_buf(),
            every,
            config.backup_keep.unwrap_or(aurora::backups::DEFAULT_KEEP),
        )
    });
    let drill = Some(
        config
            .drill_every
            .unwrap_or(aurora::backups::DEFAULT_DRILL_EVERY),
    )
    .filter(|every| !every.is_zero())
    .map(|every| {
        aurora::backups::spawn_drill(
            store.clone(),
            config.db_path.clone(),
            store.backup_dir().to_path_buf(),
            every,
        )
    });
    // They write events, so they stop before the store closes.
    let retention = aurora::retention::spawn(store.clone(), config.retention);
    let timers: Vec<_> = [schedule, drill, retention]
        .into_iter()
        .flatten()
        .map(|task| task.abort_handle())
        .collect();
    hooks.register("backup-timers", move || async move {
        for timer in timers {
            timer.abort();
        }
        Ok(())
    });

    aurora::serve_secure(
        listener,
        store,
        async move {
            let name = signal.await;
            tracing::info!(signal = name, "shutdown signal received");
        },
        hooks,
        Some(runner),
        security,
    )
    .await
}
