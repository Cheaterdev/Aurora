//! Starting the server from a [`Config`]; shared by the console and the
//! service wrapper, which differ only in what stops the server.

use std::future::Future;

use anyhow::{Context, Result};
use aurora_store::{OpenOptions, Store};
use tokio::net::TcpListener;

use crate::config::Config;

/// Runs the server until `signal` resolves with the name of what stopped it,
/// then shuts down in phases (see `serve_secure`).
pub async fn run(
    config: Config,
    signal: impl Future<Output = &'static str> + Send + 'static,
) -> Result<()> {
    let options = OpenOptions {
        backup_dir: config.backup_dir.clone(),
        allow_unsafe_location: config.allow_unsafe_location,
        request_retention: config.request_retention,
        public_url: config.public_url.clone(),
        marker_claimed: false,
    };
    // Before the database is opened: a bad certificate must stop start-up first.
    let security = crate::Security::from_config(&config).context("TLS certificate")?;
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
    aurora_store::run_restart::set_unknown_reset_policy(
        config
            .limit_retry_wait
            .map_or(aurora_store::run_restart::DEFAULT_UNKNOWN_WAIT_MS, |wait| {
                i64::try_from(wait.as_millis()).unwrap_or(i64::MAX)
            }),
        config
            .limit_retries
            .unwrap_or(aurora_store::run_restart::DEFAULT_UNKNOWN_TRIES),
    );
    let defaults = crate::runner::RunnerOptions::default();
    let runner_options = crate::runner::RunnerOptions {
        max_runs: config.max_runs.unwrap_or(defaults.max_runs),
        max_queued_per_agent: config
            .max_queued_per_agent
            .unwrap_or(defaults.max_queued_per_agent),
        max_queue_wait: config.max_queue_wait,
        context_folders: config.context_folders,
        ..defaults
    };
    let mut runner_config =
        crate::runner::RunnerConfig::for_server(&store, listener.local_addr()?, runner_options);
    if let Some(cap) = config.transcript_max_bytes {
        runner_config.transcript_max_bytes = cap;
    }
    let runner = match crate::Runner::start(store.clone(), runner_config).await {
        Ok(runner) => runner,
        Err(err) => {
            store.close().await;
            return Err(err).context("starting the runner");
        }
    };
    let mut hooks = crate::ShutdownHooks::new();
    let schedule = config.backup_every.map(|every| {
        crate::backups::spawn_schedule(
            store.clone(),
            config.db_path.clone(),
            store.backup_dir().to_path_buf(),
            every,
            config.backup_keep.unwrap_or(crate::backups::DEFAULT_KEEP),
        )
    });
    let drill = Some(
        config
            .drill_every
            .unwrap_or(crate::backups::DEFAULT_DRILL_EVERY),
    )
    .filter(|every| !every.is_zero())
    .map(|every| {
        crate::backups::spawn_drill(
            store.clone(),
            config.db_path.clone(),
            store.backup_dir().to_path_buf(),
            every,
        )
    });
    // They write events, so they stop before the store closes.
    let retention = Some(crate::retention::spawn(store.clone(), config.retention));
    let automation_defaults = aurora_store::automations::Limits::default();
    let rule_limits = aurora_store::automations::Limits {
        max_depth: config
            .automation_max_depth
            .unwrap_or(automation_defaults.max_depth),
        per_minute: config
            .automation_per_minute
            .unwrap_or(automation_defaults.per_minute),
    };
    let webhooks = match crate::webhooks::spawn(
        store.clone(),
        crate::webhooks::Settings::from_config(&config),
    )
    .await
    {
        Ok(task) => Some(task),
        Err(err) => {
            store.close().await;
            return Err(err).context("starting webhooks");
        }
    };
    let settings = aurora_store::workflow_engine::Settings {
        agent_steps: std::env::var(crate::workflow_engine::ENV).is_ok_and(|v| v == "1"),
        rule_limits,
    };
    let engine = match crate::workflow_engine::spawn(store.clone(), runner.clone(), settings).await
    {
        Ok(task) => Some(task),
        Err(err) => {
            store.close().await;
            return Err(err).context("starting the workflow engine");
        }
    };
    let recheck = match crate::gate_recheck::spawn(store.clone()).await {
        Ok(task) => Some(task),
        Err(err) => {
            store.close().await;
            return Err(err).context("starting the gate re-check");
        }
    };
    let coordinator = match crate::coordinator::spawn(store.clone(), runner.clone()).await {
        Ok(task) => Some(task),
        Err(err) => {
            store.close().await;
            return Err(err).context("starting the coordinator");
        }
    };
    let stuck = Some(crate::notifications::spawn_stuck(store.clone()));
    let tasks = [
        schedule,
        drill,
        retention,
        webhooks,
        engine,
        recheck,
        coordinator,
        stuck,
    ];
    let timers: Vec<_> = tasks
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

    crate::serve_secure(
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
