//! A worker key against the real binary: it reaches the worker routes and is
//! refused everywhere else, including MCP, the event stream and the pages.

use std::time::Duration;

use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::workers::{self, PairRequest};
use serde_json::json;

use crate::common;
use common::harness::{Server, bootstrap, request};

const READY: Duration = Duration::from_secs(60);

/// Pairs a worker straight through the store and returns its key.
fn pair_worker(db: &std::path::Path) -> String {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a runtime");
    runtime.block_on(async {
        let store = aurora_store::Store::open(db).expect("open");
        let owner = Principal {
            user_id: 1,
            role: Role::Owner,
            scope: Scope::Write,
        };
        let key = store
            .write(move |tx| {
                let code = workers::create_pairing_code(tx, 1_000, &owner)?;
                let made = workers::pair(
                    tx,
                    1_001,
                    &PairRequest {
                        code: &code.code,
                        name: "OFFICE-PC",
                        version: "0.1.0",
                        address: None,
                    },
                )?;
                Ok(made.key)
            })
            .await
            .expect("paired");
        store.close().await;
        key
    })
}

#[test]
fn a_worker_key_reaches_only_the_worker_routes() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let worker = pair_worker(&db);
    let mut server = Server::spawn(&db, None);
    server.wait_ready(READY).expect("ready");
    let addr = server.addr.clone();

    // The owner's key works, so the refusals below are about the worker key.
    let reply = request(&addr, &owner, "GET", "/api/v1/projects", None, None).expect("answered");
    assert_eq!(reply.status, 200, "{}", reply.body);

    let project = json!({"key": "WRK", "name": "Worker made"});
    let mcp = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let refused: [(&str, &str, Option<&serde_json::Value>); 9] = [
        ("GET", "/api/v1/auth/me", None),
        ("GET", "/api/v1/projects", None),
        ("POST", "/api/v1/projects", Some(&project)),
        ("GET", "/api/v1/events", None),
        ("GET", "/api/v1/agents", None),
        ("POST", "/api/v1/keys", Some(&json!({"name": "more"}))),
        ("GET", "/api/v1/users", None),
        ("GET", "/events/stream", None),
        ("POST", "/mcp", Some(&mcp)),
    ];
    for (method, path, body) in refused {
        let reply = request(&addr, &worker, method, path, body, None).expect("answered");
        assert_eq!(reply.status, 403, "{method} {path}: {}", reply.body);
        assert!(
            reply.body.contains("worker routes"),
            "{method} {path}: {}",
            reply.body
        );
    }
    for path in ["/", "/projects/WRK", "/keys", "/mcp-setup"] {
        let reply = request(&addr, &worker, "GET", path, None, None).expect("answered");
        assert!(
            !reply.is_success(),
            "page {path} answered {}: {}",
            reply.status,
            reply.body
        );
    }
    // Nothing was made with the worker key.
    let reply = request(&addr, &owner, "GET", "/api/v1/projects", None, None).expect("answered");
    assert!(!reply.body.contains("WRK"), "{}", reply.body);
    // No worker route exists yet; that the layer lets a worker key through to
    // `/worker/...` is covered by the unit tests in `src/auth.rs`.
    server.kill();
}
