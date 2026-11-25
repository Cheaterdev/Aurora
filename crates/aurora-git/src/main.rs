//! `aurora-git [--config <file>]`: see `docs/git-extension.md`.

use std::path::PathBuf;
use std::process::ExitCode;

use aurora_git::{build, config::Config, missing_permissions, server};

const USAGE: &str = "usage: aurora-git [--config <file>]\n\
    Settings come from the file and from AURORA_URL, AURORA_EXTENSION_KEY, \
    AURORA_GIT_WEBHOOK_SECRET, AURORA_GIT_LISTEN and AURORA_GIT_STATE \
    (see docs/git-extension.md).";

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_ansi(false)
        .init();
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("aurora-git: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let mut file: Option<PathBuf> = std::env::var_os("AURORA_GIT_CONFIG").map(PathBuf::from);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => {
                file = Some(args.next().ok_or("--config needs a file name")?.into());
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    let config = Config::load(file.as_deref(), &|name| std::env::var(name).ok())?;
    let listen = config.listen.clone();
    let failpoint = std::env::var("AURORA_GIT_FAILPOINT").ok();
    let app = build(config, failpoint)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    runtime.block_on(async move {
        match missing_permissions(&app.ctx.aurora, &app.ctx.config).await {
            Ok(missing) if missing.is_empty() => tracing::info!("the extension key has the permissions it needs"),
            Ok(missing) => {
                return Err(format!(
                    "the extension key lacks permissions: {}; update the extension's manifest in Aurora",
                    missing.join(", ")
                ));
            }
            Err(aurora_git::aurora::Fail::Retry { message, .. }) => {
                tracing::warn!("could not check the permissions now: {message}; deliveries will be answered 503 until Aurora is back");
            }
            Err(aurora_git::aurora::Fail::Fatal(message)) => {
                return Err(format!("Aurora refused the extension key: {message}"));
            }
        }
        let listener = tokio::net::TcpListener::bind(&listen)
            .await
            .map_err(|e| format!("cannot listen on {listen}: {e}"))?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        tracing::info!(%addr, "listening for GitHub webhooks");
        axum::serve(listener, server::router(app))
            .with_graceful_shutdown(async {
                let _ = tokio::signal::ctrl_c().await;
            })
            .await
            .map_err(|e| e.to_string())
    })
}
