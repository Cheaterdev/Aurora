//! The `/runs` page and its live part. Runs are inserted as rows, with no
//! runner, so statuses and order stay as written.

use std::net::SocketAddr;

use aurora_store::Store;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

mod common;

struct Server {
    addr: SocketAddr,
    store: Store,
    owner: String,
    stop: Option<oneshot::Sender<()>>,
    _dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

impl Server {
    async fn start() -> Server {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        let owner = common::owner_key(&store).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        tokio::spawn(aurora::serve(
            listener,
            store.clone(),
            async {
                let _ = stopped.await;
            },
            aurora::ShutdownHooks::new(),
        ));
        Server {
            addr,
            store,
            owner,
            stop: Some(stop),
            _dir: dir,
        }
    }

    async fn request(
        &self,
        method: &str,
        path: &str,
        key: Option<&str>,
        body: &str,
    ) -> (u16, String) {
        let auth = key.map_or(String::new(), |k| format!("Authorization: Bearer {k}\r\n"));
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{auth}\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut text = String::new();
        stream.read_to_string(&mut text).await.unwrap();
        let status = text.split(' ').nth(1).unwrap().parse().unwrap();
        let body = text.split_once("\r\n\r\n").map_or("", |(_, b)| b);
        (status, body.to_string())
    }

    async fn page(&self, path: &str) -> String {
        let (status, body) = self.request("GET", path, Some(&self.owner), "").await;
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        let (status, text) = self
            .request(
                "POST",
                &format!("/api/v1{path}"),
                Some(&self.owner),
                &body.to_string(),
            )
            .await;
        assert!((200..300).contains(&status), "{path}: {text}");
        serde_json::from_str(text.trim()).unwrap()
    }

    /// Projects AA and BB with one issue each, and the agents `ant` and `bee`.
    /// Returns the agent ids and `ant`'s key.
    async fn world(&self) -> (i64, i64, String) {
        for key in ["AA", "BB"] {
            self.post(
                "/projects",
                json!({"key": key, "name": format!("Project {key}")}),
            )
            .await;
            self.post(
                &format!("/projects/{key}/issue-types"),
                json!({"name": "Task"}),
            )
            .await;
            self.post(
                &format!("/projects/{key}/issues"),
                json!({"title": format!("Title of {key}")}),
            )
            .await;
        }
        let mut agents = Vec::new();
        for name in ["ant", "bee"] {
            let made = self
                .post(
                    "/agents",
                    json!({"name": name, "command": "x", "projects": ["AA"], "create_key": true}),
                )
                .await;
            let id = made["agent"]["id"].as_i64().unwrap();
            agents.push((id, made["key"].as_str().unwrap().to_string()));
        }
        (agents[0].0, agents[1].0, agents[0].1.clone())
    }

    /// One run row on the only issue of `project` (AA is 1, BB is 2).
    async fn run(&self, id: i64, agent: i64, project: i64, status: &'static str) {
        let (started, finished) = match status {
            "queued" => ("NULL", "NULL"),
            "running" => ("1000", "NULL"),
            _ => ("1000", "6000"),
        };
        let duration = if finished == "NULL" { "NULL" } else { "5000" };
        self.store
            .write(move |tx| {
                tx.execute(
                    &format!(
                        "INSERT INTO run (id, agent_id, issue_id, project_id, reason, status,
                                          boot_id, message, created, queued_at, started, finished,
                                          duration_ms)
                         VALUES ({id}, {agent}, {project}, {project}, 'manual', '{status}',
                                 'boot', 'hi', 500, 500, {started}, {finished}, {duration})"
                    ),
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }
}

/// The ids of the listed runs, top to bottom.
fn listed(body: &str) -> Vec<i64> {
    body.split(" data-run=\"")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap().parse().unwrap())
        .collect()
}

#[tokio::test]
async fn an_empty_list_and_a_filter_that_matches_nothing_say_different_things() {
    let server = Server::start().await;
    let (ant, _, _) = server.world().await;

    let empty = server.page("/runs").await;
    assert!(empty.contains("No runs yet."), "{empty}");
    assert!(!empty.contains("No runs match these filters."));

    server.run(1, ant, 1, "succeeded").await;
    let none = server.page("/runs?status=failed").await;
    assert!(none.contains("No runs match these filters."), "{none}");
    assert!(!none.contains("No runs yet."));
    let unknown = server.page("/runs?project=NOPE").await;
    assert!(unknown.contains("No runs match these filters."));
}

#[tokio::test]
async fn runs_are_newest_first_with_their_facts_and_each_filter_narrows_them() {
    let server = Server::start().await;
    let (ant, bee, _) = server.world().await;
    server.run(1, ant, 1, "succeeded").await;
    server.run(2, bee, 2, "failed").await;
    server.run(3, ant, 2, "running").await;
    server.run(4, bee, 1, "queued").await;

    let all = server.page("/runs").await;
    assert_eq!(listed(&all), [4, 3, 2, 1]);
    for text in [
        "href=\"/p/AA/runs/1\"",
        "href=\"/p/BB/runs/3\"",
        "Title of AA",
        ">bee</div>",
        "data-value=\"BB\"",
        "Queued ",
        "running for ",
        "1 running · 1 queued",
        "took <span class=\"num\">5 s</span>",
        "tokens not reported",
        "href=\"/runs\" aria-current=\"page\"",
    ] {
        assert!(all.contains(text), "missing {text:?}: {all}");
    }

    for (query, ids) in [
        ("status=failed", vec![2]),
        ("status=queued", vec![4]),
        (&format!("agent={ant}") as &str, vec![3, 1]),
        ("project=AA", vec![4, 1]),
        (&format!("project=BB&agent={ant}&status=running"), vec![3]),
        ("status=&agent=&project=", vec![4, 3, 2, 1]),
    ] {
        let page = server.page(&format!("/runs?{query}")).await;
        assert_eq!(listed(&page), ids, "{query}");
        let live = server.page(&format!("/runs/live?{query}")).await;
        assert!(live.starts_with("<div id=\"run-index\""), "{live}");
        assert_eq!(listed(&live), ids, "live {query}");
    }
    let chosen = server.page("/runs?status=failed").await;
    assert!(
        chosen.contains("aria-checked=\"true\" data-value=\"failed\""),
        "{chosen}"
    );
}

#[tokio::test]
async fn a_long_list_is_paged_and_the_links_keep_the_filters() {
    let server = Server::start().await;
    let (ant, _, _) = server.world().await;
    for id in 1..=51 {
        server.run(id, ant, 1, "succeeded").await;
    }
    let first = server.page("/runs?project=AA").await;
    assert_eq!(listed(&first), (2..=51).rev().collect::<Vec<_>>());
    assert!(
        first.contains("href=\"/runs?project=AA&amp;page=2\""),
        "{first}"
    );
    assert!(!first.contains(">Newer</a>"));

    let second = server.page("/runs?project=AA&page=2").await;
    assert_eq!(listed(&second), [1]);
    assert!(
        second.contains("href=\"/runs?project=AA\">Newer</a>"),
        "{second}"
    );
    assert!(!second.contains(">Older</a>"));

    let past = server.page("/runs?page=9").await;
    assert!(past.contains("No runs on this page."), "{past}");
}

#[tokio::test]
async fn the_list_needs_a_signed_in_person() {
    let server = Server::start().await;
    let (ant, _, ant_key) = server.world().await;
    server.run(1, ant, 2, "succeeded").await;
    for path in ["/runs", "/runs/live"] {
        let (status, body) = server.request("GET", path, None, "").await;
        assert!((300..400).contains(&status), "{path}: {status}");
        assert!(!body.contains("Title of BB"));
        // An agent limited to AA gets no page at all.
        let (status, body) = server.request("GET", path, Some(&ant_key), "").await;
        assert_eq!(status, 403, "{path}");
        assert!(!body.contains("Title of BB"));
    }
}
