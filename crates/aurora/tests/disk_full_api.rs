//! A full disk and oversized requests over HTTP.
//!
//! A full disk is simulated with SQLite's `max_page_count` on the writer's
//! connection: the database may not grow, which is exactly what SQLite reports
//! (SQLITE_FULL) when the volume has no room.

use aurora_store::Store;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::common;

async fn call(
    addr: std::net::SocketAddr,
    key: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, String) {
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "{method} /api/v1{path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Authorization: Bearer {key}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    // A server may answer and close before reading a very large body.
    let _ = stream.write_all(request.as_bytes()).await;
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw).await;
    let raw = String::from_utf8_lossy(&raw).into_owned();
    let status = raw.split(' ').nth(1).unwrap().parse().unwrap();
    let text = raw.split("\r\n\r\n").nth(1).unwrap_or("").trim().to_owned();
    (status, text)
}

#[tokio::test]
async fn a_full_disk_refuses_writes_keeps_reads_and_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let key = common::owner_key(&store).await;
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(aurora::serve(
        listener,
        store.clone(),
        async {
            let _ = stopped.await;
        },
        aurora::ShutdownHooks::new(),
    ));

    call(
        addr,
        &key,
        "POST",
        "/projects",
        Some(json!({"key": "TRK", "name": "T"})),
    )
    .await;
    call(
        addr,
        &key,
        "POST",
        "/projects/TRK/issue-types",
        Some(json!({"name": "Task"})),
    )
    .await;
    let (status, _) = call(
        addr,
        &key,
        "POST",
        "/projects/TRK/issues",
        Some(json!({"title": "before"})),
    )
    .await;
    assert_eq!(status, 201);

    store
        .write(|tx| {
            let pages: i64 = tx.query_row("PRAGMA page_count", [], |r| r.get(0))?;
            tx.query_row(&format!("PRAGMA max_page_count = {pages}"), [], |r| {
                r.get::<_, i64>(0)
            })?;
            Ok(())
        })
        .await
        .unwrap();

    let big = json!({"title": "big", "description": "x".repeat(40_000)});
    let (status, text) = call(
        addr,
        &key,
        "POST",
        "/projects/TRK/issues",
        Some(big.clone()),
    )
    .await;
    assert_eq!(status, 507, "{text}");
    assert!(text.contains("disk is full"), "{text}");

    let (status, text) = call(addr, &key, "GET", "/projects/TRK/issues", None).await;
    assert_eq!(status, 200, "reads keep working: {text}");
    assert!(text.contains("before") && !text.contains("big"));

    store
        .write(|tx| {
            tx.query_row("PRAGMA max_page_count = 1073741823", [], |r| {
                r.get::<_, i64>(0)
            })?;
            Ok(())
        })
        .await
        .unwrap();
    let (status, text) = call(addr, &key, "POST", "/projects/TRK/issues", Some(big)).await;
    assert_eq!(
        status, 201,
        "the server recovers when space returns: {text}"
    );

    let _ = stop.send(());
    let _ = server.await;
    store.close().await;
}

#[tokio::test]
async fn an_oversized_request_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let key = common::owner_key(&store).await;
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(aurora::serve(
        listener,
        store.clone(),
        async {
            let _ = stopped.await;
        },
        aurora::ShutdownHooks::new(),
    ));

    // A server that refuses early closes with the body unread, which the
    // client may see as a reset that discards the 413 it was about to read.
    // Both outcomes are correct; accepting the body is not.
    let body = json!({"key": "TRK", "name": "x".repeat(2 * 1024 * 1024)}).to_string();
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut reader, mut writer) = stream.into_split();
    let head = format!(
        "POST /api/v1/projects HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Authorization: Bearer {key}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n",
        body.len()
    );
    let writing = tokio::spawn(async move {
        let _ = writer.write_all(head.as_bytes()).await;
        let _ = writer.write_all(body.as_bytes()).await;
        writer
    });
    let mut raw = Vec::new();
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        reader.read_to_end(&mut raw),
    )
    .await;
    let _ = writing.await;
    let raw = String::from_utf8_lossy(&raw).into_owned();
    if !raw.is_empty() {
        assert!(raw.starts_with("HTTP/1.1 413"), "{raw}");
    }

    let (status, text) = call(addr, &key, "GET", "/projects", None).await;
    assert_eq!(status, 200, "{text}");
    assert!(!text.contains("TRK"), "the oversized body was accepted");

    let _ = stop.send(());
    let _ = server.await;
    store.close().await;
}
