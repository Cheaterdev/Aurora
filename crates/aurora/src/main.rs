use std::process::ExitCode;

use anyhow::Result;
use aurora::config::{Command, Config, USAGE};
use tracing_subscriber::EnvFilter;

fn init_logging() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
}

fn main() -> ExitCode {
    aurora_store::keep_flushing();
    let command = match Config::parse(std::env::args().skip(1), |k| std::env::var(k).ok()) {
        Ok(command) => command,
        Err(err) => {
            eprintln!("aurora: {err:#}");
            return ExitCode::FAILURE;
        }
    };
    // The service wrapper logs to a file and builds its own runtime, so it is
    // handed over before the console logger and this runtime exist.
    if let Command::Service(service) = command {
        return aurora::service::run_command(service);
    }
    init_logging();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("aurora: cannot start the async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(dispatch(command))
}

async fn dispatch(command: Command) -> ExitCode {
    let config = match command {
        Command::Run(config) => config,
        Command::Check(check) => return aurora::check::run(&check),
        Command::Compact(compact) => return aurora::compact::run(&compact).await,
        Command::Import(import) => return aurora::import::run(&import).await,
        Command::ImportPlan(plan) => return aurora::import::plan::run(&plan).await,
        Command::ResetPassword(reset) => return aurora::passwd::run(&reset).await,
        Command::Backup(backup) => return aurora::backups::run_backup(&backup),
        Command::Restore(restore) => return aurora::backups::run_restore(&restore),
        Command::Recover(recover) => return aurora::backups::run_recover(&recover),
        Command::Service(_) => return ExitCode::FAILURE,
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
    // Registered before the server starts answering so an early signal is not lost.
    let signal = aurora::shutdown_signal();
    aurora::launch::run(config, signal).await
}
