//! What is left of the automations page: its address leads to Workflows.

use std::net::SocketAddr;
use std::time::Duration;

use aurora_store::Store;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

/// The status and the head of the answer.
async fn send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    extra: &str,
    body: &str,
) -> (u16, String) {
    let text = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{extra}\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(text.as_bytes()).await.unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    let head = raw.split("\r\n\r\n").next().unwrap_or("").to_string();
    let status = head.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap();
    (status, head)
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.split("\r\n")
        .filter_map(|line| line.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
}

#[tokio::test]
async fn the_old_page_leads_to_workflows() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(aurora::serve(
        listener,
        store,
        async {
            let _ = stopped.await;
        },
        aurora::ShutdownHooks::new(),
    ));
    let form = "Content-Type: application/x-www-form-urlencoded\r\n";
    let (status, head) = send(
        addr,
        "POST",
        "/setup",
        form,
        "name=owner&password=Correct-Horse-Battery-9",
    )
    .await;
    assert_eq!(status, 303, "{head}");
    let cookie = header(&head, "set-cookie")
        .and_then(|c| c.split(';').next())
        .unwrap();
    let signed_in = format!("Cookie: {cookie}\r\n");

    for (path, target) in [
        ("/p/WEB/automations", "/p/WEB/workflows"),
        (
            "/p/WEB/automations?before=7",
            "/p/WEB/workflows?before=7#rule-log",
        ),
        ("/p/WEB/automations?done=created", "/p/WEB/workflows"),
    ] {
        let (status, head) = send(addr, "GET", path, &signed_in, "").await;
        assert_eq!(status, 303, "{path}: {head}");
        assert_eq!(header(&head, "location"), Some(target), "{path}");
    }
    // The page's own forms are gone.
    let posted = format!("{signed_in}Origin: http://localhost\r\n{form}");
    let (status, head) = send(addr, "POST", "/p/WEB/automations/new", &posted, "json=x").await;
    assert_eq!(status, 404, "{head}");

    let _ = stop.send(());
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("server stops")
        .unwrap()
        .unwrap();
}
