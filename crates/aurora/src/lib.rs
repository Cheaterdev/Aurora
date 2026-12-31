//! The Aurora server: configuration and the HTTP surface.

pub mod agents;
mod ai_tools;
pub mod areas;
mod artifacts;
pub mod auth;
pub mod automations;
pub mod backups;
mod base_freshness;
mod card_review;
mod chats;
pub mod check;
pub mod claude_args;
pub mod compact;
pub mod completion;
pub mod config;
mod contained;
pub mod contexts;
pub mod coordinator;
mod coordinator_model;
pub mod copies;
pub mod dashboards;
pub mod extensions;
pub mod gate_recheck;
pub mod gitwork;
pub mod housekeeping;
pub mod idem;
pub mod import;
mod inbox;
pub mod launch;
pub mod markdown;
pub mod mcp;
mod node_limits;
pub mod notes;
pub mod notifications;
mod oauth;
pub mod pages;
pub mod passwd;
pub mod prompts;
pub mod retention;
pub mod routes;
pub mod runner;
pub mod runs;
pub mod service;
pub mod session;
pub mod session_words;
pub mod shield;
pub mod shutdown;
#[cfg_attr(windows, path = "signal/windows.rs")]
#[cfg_attr(not(windows), path = "signal/other.rs")]
mod signal;
pub mod supervise;
mod teams;
mod test_definitions;
pub mod tls;
pub mod transcript;
mod validation;
mod validation_policy;
pub mod webhooks;
mod whole_check;
mod why_blocked;
mod worker_builds;
mod worker_output;
mod worker_runs;
mod workers;
pub mod workflow_engine;
pub mod workflows;

use std::any::Any;
use std::future::{Future, IntoFuture};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use aurora_store::Store;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tower_http::catch_panic::CatchPanicLayer;

use completion::Checks;
use pages::Live;
pub use runner::Runner;
pub use shield::{Security, Shield};
pub use shutdown::ShutdownHooks;
pub use signal::shutdown_signal;
pub use supervise::spawn_supervised;
use validation::Validations;

/// How long in-flight requests get to finish once shutdown starts; after that
/// the remaining connections are abandoned and shutdown continues.
pub const HTTP_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Serialize)]
struct Health {
    status: &'static str,
    schema_version: i64,
    version: &'static str,
}

async fn health(State(store): State<Store>) -> Json<Health> {
    Json(Health {
        status: "ok",
        schema_version: store.schema_version(),
        version: env!("CARGO_PKG_VERSION"),
    })
}

fn app_routes(store: Store) -> Router<Store> {
    // Nothing stops these streams; only `serve` can end them at shutdown.
    let (live, _control) = Live::start(store.clone());
    let shield = Shield::default().with_public_url(store.live_public_url());
    app_routes_with(
        store,
        live,
        None,
        (Checks::default(), Validations::default()),
        worker_runs::Polls::default(),
        Arc::new(shield),
        Arc::default(),
    )
    .layer(axum::Extension(pages::WorkerProgram::locate(None)))
}

async fn strict_transport_security(req: Request, next: Next) -> Response {
    let mut response = next.run(req).await;
    response.headers_mut().insert(
        header::STRICT_TRANSPORT_SECURITY,
        HeaderValue::from_static("max-age=31536000"),
    );
    response
}

/// `runner` is `None` for a server without one (most tests): the routes that
/// start or cancel a run then answer 503.
fn app_routes_with(
    store: Store,
    live: Live,
    runner: Option<Runner>,
    // What runs the project's own commands.
    (checks, validations): (Checks, Validations),
    polls: worker_runs::Polls,
    shield: Arc<Shield>,
    webhook_policy: Arc<aurora_store::webhooks::UrlPolicy>,
) -> Router<Store> {
    let hsts = shield.settings().hsts;
    let outputs = worker_output::Outputs::new(
        runner
            .as_ref()
            .map_or(transcript::DEFAULT_MAX_BYTES, Runner::transcript_max_bytes),
    );
    let router = Router::new()
        .route("/health", get(health))
        .nest("/api/v1", routes::api_router(store.clone()))
        .merge(mcp::router())
        .merge(oauth::router())
        .merge(pages::router(store, live))
        .layer(axum::Extension(runner))
        .layer(axum::Extension(checks))
        .layer(axum::Extension(validations))
        .layer(axum::Extension(polls))
        .layer(axum::Extension(outputs))
        .layer(axum::Extension(webhook_policy));
    let router = if hsts {
        router.layer(middleware::from_fn(strict_transport_security))
    } else {
        router
    };
    router.layer(axum::Extension(shield))
}

fn panic_response(payload: Box<dyn Any + Send + 'static>) -> Response {
    let message = supervise::panic_message(payload.as_ref());
    tracing::error!(panic = %message, "request handler panicked");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(header::CONTENT_TYPE, "application/json")],
        r#"{"error":"internal server error"}"#,
    )
        .into_response()
}

/// Layers every router shares; a handler panic becomes a 500 for that request only.
fn with_layers(router: Router) -> Router {
    router.layer(CatchPanicLayer::custom(panic_response))
}

pub fn router(store: Store) -> Router {
    with_layers(app_routes(store.clone()).with_state(store))
}

/// Serves until `shutdown` resolves, then stops accepting connections, lets
/// in-flight requests finish (up to [`HTTP_DRAIN_TIMEOUT`]), runs `hooks` and
/// closes the store so the writer drains its queue and checkpoints the WAL.
pub async fn serve(
    listener: TcpListener,
    store: Store,
    shutdown: impl Future<Output = ()> + Send + 'static,
    hooks: ShutdownHooks,
) -> Result<()> {
    serve_with(listener, store, shutdown, hooks, None).await
}

/// [`serve`] with a [`Runner`] (see `Runner::start`): its shutdown runs as a
/// hook, after the HTTP drain and before the store closes.
pub async fn serve_with(
    listener: TcpListener,
    store: Store,
    shutdown: impl Future<Output = ()> + Send + 'static,
    hooks: ShutdownHooks,
    runner: Option<Runner>,
) -> Result<()> {
    serve_secure(
        listener,
        store,
        shutdown,
        hooks,
        runner,
        Security::default(),
    )
    .await
}

/// [`serve_with`] with TLS, secure cookies and rate limits as in `security`.
pub async fn serve_secure(
    listener: TcpListener,
    store: Store,
    shutdown: impl Future<Output = ()> + Send + 'static,
    mut hooks: ShutdownHooks,
    runner: Option<Runner>,
    security: Security,
) -> Result<()> {
    let Security {
        settings,
        tls,
        webhook_policy,
        worker_program,
    } = security;
    idem::register_purge_stop(
        &mut hooks,
        idem::spawn_purge(store.clone(), idem::PURGE_INTERVAL),
    );
    // Files a crash left between marking and deleting go now.
    let sweeping = store.clone();
    tokio::spawn(async move { artifacts::sweep(&sweeping).await });
    if let Some(runner) = runner.clone() {
        hooks.register("runner", move || async move {
            runner.shutdown().await;
            Ok(())
        });
    }
    // Open event streams never finish on their own: they must end when
    // shutdown starts, or the drain would wait for them.
    let (live, control) = Live::start(store.clone());
    // A check that is still running must not hold the drain: it is killed as
    // shutdown starts, and its request is answered "repeat it".
    let checks = Checks::default();
    // Before anything is served: what a previous server left is settled first.
    checks.clean_up(&store).await;
    let validations = Validations::default();
    validations
        .start(&store)
        .await
        .context("settling validation runs")?;
    let draining = validations.clone();
    hooks.register("validation", move || async move {
        draining.drain().await;
        Ok(())
    });
    // Held worker polls answer at once, for the same reason.
    let polls = worker_runs::Polls::default();
    let facts = pages::ServerFacts {
        listen: listener.local_addr().ok(),
        tls: tls.is_some(),
        trust_proxy: settings.trust_proxy,
    };
    let app = with_layers(
        app_routes_with(
            store.clone(),
            live,
            runner,
            (checks.clone(), validations.clone()),
            polls.clone(),
            Arc::new(Shield::new(settings).with_public_url(store.live_public_url())),
            Arc::new(webhook_policy),
        )
        .layer(axum::Extension(facts))
        .layer(axum::Extension(pages::WorkerProgram::locate(
            worker_program,
        )))
        .with_state(store.clone()),
    );
    let shutdown = async move {
        shutdown.await;
        checks.stop_all();
        validations.stop_all();
        polls.stop_all();
        control.stop();
    };
    serve_router(
        listener,
        tls,
        app,
        store,
        shutdown,
        hooks,
        HTTP_DRAIN_TIMEOUT,
    )
    .await
}

async fn serve_router(
    listener: TcpListener,
    tls: Option<tokio_rustls::TlsAcceptor>,
    app: Router,
    store: Store,
    shutdown: impl Future<Output = ()> + Send + 'static,
    hooks: ShutdownHooks,
    drain_timeout: Duration,
) -> Result<()> {
    let listener = tls::SecureListener::new(listener, tls).context("preparing the listener")?;
    let (draining, drain_started) = oneshot::channel::<()>();
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<shield::Peer>(),
    )
    .with_graceful_shutdown(async move {
        shutdown.await;
        tracing::info!("draining in-flight requests");
        let _ = draining.send(());
    })
    .into_future();
    tokio::pin!(server);
    let deadline = async {
        if drain_started.await.is_ok() {
            tokio::time::sleep(drain_timeout).await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    let result = tokio::select! {
        served = &mut server => served.context("http server failed"),
        () = deadline => {
            tracing::warn!(
                timeout_secs = drain_timeout.as_secs_f32(),
                "in-flight requests did not finish in time; dropping them"
            );
            Ok(())
        }
    };
    tracing::info!("http server stopped");

    if !hooks.is_empty() {
        tracing::info!(count = hooks.len(), "running shutdown hooks");
        hooks.run().await;
    }
    tracing::info!("closing the store");
    store.close().await;
    tracing::info!("shutdown complete");
    result
}

#[cfg(test)]
mod idem_crash_tests;

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    use super::*;

    async fn get_raw(addr: std::net::SocketAddr, path: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).await.unwrap();
        raw
    }

    #[derive(Clone, Default)]
    struct LogBuffer(Arc<Mutex<Vec<u8>>>);

    impl Write for LogBuffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl LogBuffer {
        fn text(&self) -> String {
            let bytes = self.0.lock().unwrap_or_else(|p| p.into_inner()).clone();
            String::from_utf8_lossy(&bytes).into_owned()
        }
    }

    /// Thread-local, so it sees everything the current-thread test runtime runs.
    fn capture_logs() -> (LogBuffer, tracing::subscriber::DefaultGuard) {
        let buffer = LogBuffer::default();
        let writer = buffer.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        (buffer, tracing::subscriber::set_default(subscriber))
    }

    /// Exists only in test builds; the release binary has no panic route.
    fn test_app(store: Store) -> Router {
        let routes = app_routes(store.clone())
            .route(
                "/__test/panic",
                get(|| async { panic!("handler exploded") }),
            )
            .route(
                "/__test/hang",
                get(|| async {
                    std::future::pending::<()>().await;
                }),
            );
        with_layers(routes.with_state(store))
    }

    fn temp_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        (dir, store)
    }

    #[tokio::test]
    async fn panicking_handler_returns_500_and_server_keeps_serving() {
        let (logs, _guard) = capture_logs();
        let (_dir, store) = temp_store();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let server = tokio::spawn(serve_router(
            listener,
            None,
            test_app(store.clone()),
            store,
            async {
                let _ = stopped.await;
            },
            ShutdownHooks::new(),
            HTTP_DRAIN_TIMEOUT,
        ));

        let raw = get_raw(addr, "/__test/panic").await;
        assert!(raw.starts_with("HTTP/1.1 500"), "unexpected: {raw}");
        assert!(raw.contains(r#"{"error":"internal server error"}"#));
        assert!(logs.text().contains("handler exploded"));

        for _ in 0..2 {
            let raw = get_raw(addr, "/health").await;
            assert!(raw.starts_with("HTTP/1.1 200"), "unexpected: {raw}");
        }

        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn panicking_supervised_task_is_logged_and_process_survives() {
        let (logs, _guard) = capture_logs();
        spawn_supervised("explodes", async {
            panic!("task exploded");
        })
        .await
        .unwrap();
        spawn_supervised("fails", async { anyhow::bail!("task failed") })
            .await
            .unwrap();
        spawn_supervised("fine", async { Ok(()) }).await.unwrap();

        let text = logs.text();
        assert!(text.contains("background task panicked"), "{text}");
        assert!(text.contains("task exploded"), "{text}");
        assert!(text.contains("task failed"), "{text}");
    }

    #[tokio::test]
    async fn hooks_run_in_order_after_the_server_stops_and_before_the_store_closes() {
        let (_dir, store) = temp_store();
        let marker = aurora_store::marker_path(&store_path(&_dir));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let events = Arc::new(Mutex::new(Vec::<String>::new()));

        let mut hooks = ShutdownHooks::new();
        for name in ["first", "second", "third"] {
            let events = events.clone();
            let marker = marker.clone();
            let store = store.clone();
            hooks.register(name, move || async move {
                // The server is already down, the store can still write.
                // Windows takes seconds to report a refused connection.
                let connected =
                    tokio::time::timeout(Duration::from_millis(300), TcpStream::connect(addr))
                        .await;
                let refused = !matches!(connected, Ok(Ok(_)));
                store
                    .write(move |tx| {
                        tx.execute(
                            "INSERT INTO project (key, name, created) VALUES (?1, 'P', 1)",
                            [name],
                        )?;
                        Ok(())
                    })
                    .await?;
                events
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(format!(
                        "{name} refused={refused} marker={}",
                        marker.exists()
                    ));
                if name == "second" {
                    anyhow::bail!("a failing hook must not stop the rest");
                }
                Ok(())
            });
        }

        let (stop, stopped) = oneshot::channel::<()>();
        let server = tokio::spawn(serve(
            listener,
            store.clone(),
            async {
                let _ = stopped.await;
            },
            hooks,
        ));
        assert!(get_raw(addr, "/health").await.starts_with("HTTP/1.1 200"));
        stop.send(()).unwrap();
        server.await.unwrap().unwrap();

        let events = events.lock().unwrap_or_else(|p| p.into_inner()).clone();
        assert_eq!(
            events,
            [
                "first refused=true marker=true",
                "second refused=true marker=true",
                "third refused=true marker=true",
            ]
        );
        assert!(!marker.exists(), "the store closed after the hooks");
    }

    fn store_path(dir: &tempfile::TempDir) -> std::path::PathBuf {
        dir.path().join("test.db")
    }

    #[tokio::test]
    async fn stuck_request_is_dropped_after_the_drain_timeout() {
        let (_dir, store) = temp_store();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let server = tokio::spawn(serve_router(
            listener,
            None,
            test_app(store.clone()),
            store,
            async {
                let _ = stopped.await;
            },
            ShutdownHooks::new(),
            Duration::from_millis(300),
        ));

        let mut stuck = TcpStream::connect(addr).await.unwrap();
        stuck
            .write_all(b"GET /__test/hang HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        let started = std::time::Instant::now();
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("shutdown must not wait for the stuck request")
            .unwrap()
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(250));
    }
}
