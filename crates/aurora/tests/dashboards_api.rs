//! Declarative dashboards over HTTP and on their pages: saving and checking a
//! definition, reading its data, what an agent key and an extension may do,
//! and a bad definition showing an error where the content would be.

use std::net::SocketAddr;
use std::time::Duration;

use aurora_store::Store;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const PASSWORD: &str = "Correct-Horse-Battery-9";

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_str(self.body.trim()).unwrap_or(Value::Null)
    }
}

async fn send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Resp {
    let mut text = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (k, v) in headers {
        text.push_str(&format!("{k}: {v}\r\n"));
    }
    text.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(text.as_bytes()).await.unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    Resp {
        status,
        headers,
        body: body.to_string(),
    }
}

struct Server {
    addr: SocketAddr,
    store: Store,
    cookie: String,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<anyhow::Result<()>>>,
    _dir: tempfile::TempDir,
}

impl Server {
    async fn start() -> Server {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(aurora::serve(
            listener,
            store.clone(),
            async {
                let _ = stopped.await;
            },
            aurora::ShutdownHooks::new(),
        ));
        let resp = send(
            addr,
            "POST",
            "/setup",
            &[("Content-Type", "application/x-www-form-urlencoded")],
            &format!("name=owner&password={PASSWORD}"),
        )
        .await;
        assert_eq!(resp.status, 303, "{}", resp.body);
        let cookie = resp
            .header("set-cookie")
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        Server {
            addr,
            store,
            cookie,
            stop: Some(stop),
            task: Some(task),
            _dir: dir,
        }
    }

    async fn call(&self, key: Option<&str>, method: &str, path: &str, body: &Value) -> Resp {
        let text = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let auth = key.map_or_else(
            || self.cookie.clone(),
            |key| format!("Authorization: Bearer {key}"),
        );
        let mut headers = vec![
            ("X-Requested-With", "aurora"),
            ("Content-Type", "application/json"),
        ];
        match key {
            Some(_) => headers.push(("Authorization", auth.trim_start_matches("Authorization: "))),
            None => headers.push(("Cookie", &auth)),
        }
        send(
            self.addr,
            method,
            &format!("/api/v1{path}"),
            &headers,
            &text,
        )
        .await
    }

    /// As the signed-in owner.
    async fn api(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let resp = self.call(None, method, path, &body).await;
        (resp.status, resp.json())
    }

    /// With an API key.
    async fn api_as(&self, key: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
        let resp = self.call(Some(key), method, path, &body).await;
        (resp.status, resp.json())
    }

    async fn page(&self, path: &str) -> Resp {
        send(self.addr, "GET", path, &[("Cookie", &self.cookie)], "").await
    }

    async fn shutdown(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .expect("server stops")
                .unwrap()
                .unwrap();
        }
    }
}

/// Projects WEB (two issues, one assigned) and OPS (one issue).
async fn world() -> Server {
    let server = Server::start().await;
    for (key, name, titles) in [
        ("WEB", "Website", vec!["Fix <login>", "Add search"]),
        ("OPS", "Operations", vec!["Rotate keys"]),
    ] {
        let (status, _) = server
            .api("POST", "/projects", json!({"key": key, "name": name}))
            .await;
        assert_eq!(status, 201);
        server
            .api(
                "POST",
                &format!("/projects/{key}/issue-types"),
                json!({"name": "Task"}),
            )
            .await;
        for title in titles {
            let (status, body) = server
                .api(
                    "POST",
                    &format!("/projects/{key}/issues"),
                    json!({"title": title}),
                )
                .await;
            assert_eq!(status, 201, "{body}");
        }
    }
    server
}

fn definition(name: &str, title: &str) -> Value {
    json!({
        "name": name,
        "title": title,
        "description": "Where the work stands.",
        "widgets": [
            { "title": "Open issues", "type": "count", "source": "issues" },
            { "title": "By project", "type": "chart", "source": "issues", "group_by": "project" },
            { "title": "Issues", "type": "table", "source": "issues",
              "columns": ["issue", "title", "state"], "sort": { "by": "title", "order": "asc" } },
            { "title": "Runs this week", "type": "count", "source": "runs",
              "window": { "field": "finished", "last": "7d" } },
            { "title": "Cost by day", "type": "chart", "source": "runs", "metric": "cost",
              "group_by": "day", "window": { "field": "finished", "last": "7d" } }
        ]
    })
}

async fn save_with_request_id(server: &Server, id: &str) -> Resp {
    send(
        server.addr,
        "POST",
        "/api/v1/dashboards",
        &[
            ("Cookie", &server.cookie),
            ("X-Requested-With", "aurora"),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", id),
        ],
        &definition("repeat", "Repeat").to_string(),
    )
    .await
}

#[tokio::test]
async fn definitions_are_checked_saved_read_and_deleted_over_the_api() {
    let server = world().await;
    let (status, listed) = server.api("GET", "/dashboards", Value::Null).await;
    assert_eq!((status, listed), (200, json!([])));

    // The dry run says what is wrong and where; saving refuses the same thing.
    let bad = json!({"name": "ops", "title": "Ops", "widgets": [
        {"title": "x", "type": "count", "source": "runs"},
        {"title": "y", "type": "pie", "source": "issues"}
    ]});
    let (status, check) = server
        .api("POST", "/dashboards/validate", bad.clone())
        .await;
    assert_eq!(status, 200);
    assert_eq!(check["valid"], false);
    let errors = check["errors"].to_string();
    assert!(errors.contains("widgets[0].window"), "{errors}");
    assert!(errors.contains("widgets[1].type"), "{errors}");
    let (status, refused) = server.api("POST", "/dashboards", bad).await;
    assert_eq!(status, 422);
    assert!(
        refused["error"].to_string().contains("widgets[0].window"),
        "{refused}"
    );
    let (status, good) = server
        .api("POST", "/dashboards/validate", definition("ops", "Ops"))
        .await;
    assert_eq!((status, good["valid"].clone()), (200, json!(true)));
    let (status, _) = server
        .api("POST", "/dashboards", json!(["not", "an", "object"]))
        .await;
    assert_eq!(status, 422);

    let (status, made) = server
        .api("POST", "/dashboards", definition("ops", "Ops"))
        .await;
    assert_eq!(status, 201, "{made}");
    assert_eq!(made["name"], "ops");
    assert_eq!(made["widgets"], 5);
    assert_eq!(made["extension"], Value::Null);
    let (status, again) = server
        .api("POST", "/dashboards", definition("ops", "Ops"))
        .await;
    assert_eq!(status, 409, "{again}");
    let (_, listed) = server.api("GET", "/dashboards", Value::Null).await;
    assert_eq!(listed.as_array().map(Vec::len), Some(1));
    assert!(
        listed[0].get("definition").is_none(),
        "a list has no definitions"
    );
    let (status, one) = server.api("GET", "/dashboards/ops", Value::Null).await;
    assert_eq!(status, 200);
    assert_eq!(one["definition"]["title"], "Ops");

    let mut changed = definition("ops", "Operations");
    changed["widgets"] = json!([{ "title": "All", "type": "count", "source": "issues" }]);
    let (status, put) = server.api("PUT", "/dashboards/ops", changed).await;
    assert_eq!(status, 200, "{put}");
    assert_eq!(
        (put["title"].as_str(), put["widgets"].as_i64()),
        (Some("Operations"), Some(1))
    );
    let (status, _) = server
        .api("PUT", "/dashboards/ops", definition("other", "Other"))
        .await;
    assert_eq!(status, 422, "a name cannot change");
    let (status, _) = server
        .api("PUT", "/dashboards/missing", definition("missing", "M"))
        .await;
    assert_eq!(status, 404);

    // A repeated request id applies once.
    let first = save_with_request_id(&server, "repeat-request-1").await;
    let second = save_with_request_id(&server, "repeat-request-1").await;
    assert_eq!((first.status, second.status), (201, 201));
    assert_eq!(second.header("idempotent-replay"), Some("true"));
    let (_, listed) = server.api("GET", "/dashboards", Value::Null).await;
    assert_eq!(listed.as_array().map(Vec::len), Some(2));

    let (status, _) = server
        .api("DELETE", "/dashboards/repeat", Value::Null)
        .await;
    assert_eq!(status, 204);
    let (status, _) = server.api("GET", "/dashboards/repeat", Value::Null).await;
    assert_eq!(status, 404);
    let (status, _) = server
        .api("GET", "/dashboards/repeat/data", Value::Null)
        .await;
    assert_eq!(status, 404);
    server.shutdown().await;
}

#[tokio::test]
async fn the_data_has_each_widget_with_its_numbers_or_its_error() {
    let server = world().await;
    let mut value = definition("ops", "Ops");
    value["widgets"].as_array_mut().unwrap().push(json!(
        { "title": "Broken", "type": "count", "source": "issues",
          "where": [{ "field": "project", "op": "eq", "value": "GONE" }] }
    ));
    server.api("POST", "/dashboards", value).await;
    let (status, data) = server.api("GET", "/dashboards/ops/data", Value::Null).await;
    assert_eq!(status, 200, "{data}");
    assert!(data.get("error").is_none());
    let widgets = data["widgets"].as_array().unwrap();
    assert_eq!(widgets.len(), 6);
    assert_eq!(widgets[0]["data"]["value"], 3);
    assert_eq!(widgets[0]["type"], "count");
    let chart = widgets[1]["data"]["points"].as_array().unwrap();
    assert_eq!(chart.len(), 2);
    assert_eq!(
        (chart[0]["label"].as_str(), chart[0]["value"].as_i64()),
        (Some("WEB"), Some(2))
    );
    let table = &widgets[2]["data"];
    assert_eq!(table["rows"].as_array().map(Vec::len), Some(3));
    assert_eq!(table["rows"][0][1], "Add search");
    assert_eq!(widgets[3]["data"]["value"], 0);
    assert_eq!(widgets[3]["data"]["metric"], "count");
    // No run reported a cost, so the day buckets carry no value.
    assert_eq!(
        widgets[4]["data"]["points"].as_array().map(Vec::len),
        Some(7)
    );
    assert_eq!(widgets[4]["data"]["points"][0]["value"], Value::Null);
    assert_eq!(widgets[5]["error"], "there is no project `GONE`");
    assert!(widgets[5].get("data").is_none());
    server.shutdown().await;
}

#[tokio::test]
async fn an_agent_key_reads_only_its_projects_and_cannot_save() {
    let server = world().await;
    server
        .api("POST", "/dashboards", definition("ops", "Ops"))
        .await;
    let (status, made) = server
        .api(
            "POST",
            "/agents",
            json!({"name": "bot", "command": "echo", "projects": ["OPS"], "create_key": true}),
        )
        .await;
    assert_eq!(status, 201, "{made}");
    let key = made["key"].as_str().unwrap().to_string();
    let (status, data) = server
        .api_as(&key, "GET", "/dashboards/ops/data", Value::Null)
        .await;
    assert_eq!(status, 200, "{data}");
    assert_eq!(data["widgets"][0]["data"]["value"], 1, "only OPS-1");
    let (status, _) = server.api_as(&key, "GET", "/dashboards", Value::Null).await;
    assert_eq!(status, 200);
    let (status, body) = server
        .api_as(&key, "POST", "/dashboards", definition("mine", "Mine"))
        .await;
    assert_eq!(status, 403, "{body}");
    let (status, _) = server
        .api_as(&key, "DELETE", "/dashboards/ops", Value::Null)
        .await;
    assert_eq!(status, 403);
    let (status, _) = server
        .api_as(
            &key,
            "POST",
            "/dashboards/validate",
            definition("mine", "Mine"),
        )
        .await;
    assert_eq!(status, 200, "a dry run changes nothing");
    server.shutdown().await;
}

async fn extension(server: &Server, name: &str, permissions: &[&str]) -> String {
    let (status, made) = server
        .api(
            "POST",
            "/extensions",
            json!({"name": name, "version": "1.0.0", "api_version": 1, "permissions": permissions}),
        )
        .await;
    assert_eq!(status, 201, "{made}");
    made["key"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn an_extension_ships_dashboards_with_its_permission_and_they_go_with_it() {
    let server = world().await;
    let without = extension(&server, "no-dashboards", &["issues.read"]).await;
    let (status, body) = server
        .api_as(&without, "GET", "/dashboards", Value::Null)
        .await;
    assert_eq!(status, 403);
    assert!(body.to_string().contains("dashboards.manage"), "{body}");
    let (status, body) = server
        .api_as(&without, "POST", "/dashboards", definition("x", "X"))
        .await;
    assert_eq!(status, 403, "{body}");

    let with = extension(&server, "reports", &["dashboards.manage"]).await;
    let (status, made) = server
        .api_as(
            &with,
            "POST",
            "/dashboards",
            definition("shipped", "Shipped"),
        )
        .await;
    assert_eq!(status, 201, "{made}");
    assert_eq!(made["extension"], "reports");
    let (status, check) = server
        .api_as(&with, "POST", "/dashboards/validate", json!({"name": "x"}))
        .await;
    assert_eq!((status, check["valid"].clone()), (200, json!(false)));
    let (status, data) = server
        .api_as(&with, "GET", "/dashboards/shipped/data", Value::Null)
        .await;
    assert_eq!(status, 200, "{data}");
    assert_eq!(data["widgets"][0]["data"]["value"], 3);
    assert_eq!(data["extension"], "reports");

    // A person's dashboard is not the extension's to change.
    server
        .api("POST", "/dashboards", definition("mine", "Mine"))
        .await;
    let (status, body) = server
        .api_as(
            &with,
            "PUT",
            "/dashboards/mine",
            definition("mine", "Taken"),
        )
        .await;
    assert_eq!(status, 403, "{body}");
    let (status, _) = server
        .api_as(&with, "DELETE", "/dashboards/mine", Value::Null)
        .await;
    assert_eq!(status, 403);
    // The owner may change what an extension shipped.
    let (status, _) = server
        .api(
            "PUT",
            "/dashboards/shipped",
            definition("shipped", "Renamed by owner"),
        )
        .await;
    assert_eq!(status, 200);

    let (_, list) = server.api("GET", "/extensions", Value::Null).await;
    let id = list
        .as_array()
        .and_then(|all| all.iter().find(|e| e["name"] == "reports"))
        .and_then(|e| e["id"].as_i64())
        .unwrap();
    let (status, _) = server
        .api("DELETE", &format!("/extensions/{id}"), Value::Null)
        .await;
    assert_eq!(status, 204);
    let (_, listed) = server.api("GET", "/dashboards", Value::Null).await;
    let names: Vec<_> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["mine"]);
    server.shutdown().await;
}

#[tokio::test]
async fn the_pages_show_each_widget_and_say_what_is_wrong_instead_of_going_blank() {
    let server = world().await;
    let anonymous = send(server.addr, "GET", "/dashboards", &[], "").await;
    assert!(
        anonymous.status == 303 || anonymous.status == 401,
        "{}",
        anonymous.status
    );

    let empty = server.page("/dashboards").await;
    assert_eq!(empty.status, 200);
    assert!(empty.body.contains("No dashboards yet."));
    assert!(
        empty.body.contains("POST /api/v1/dashboards"),
        "how to add one"
    );
    assert!(
        empty.body.contains("href=\"/dashboards\""),
        "the navigation links to it"
    );

    let mut value = definition("ops", "Work <overview>");
    value["widgets"].as_array_mut().unwrap().push(json!(
        { "title": "Of a missing project", "type": "count", "source": "issues",
          "where": [{ "field": "project", "op": "eq", "value": "GONE" }] }
    ));
    server.api("POST", "/dashboards", value).await;
    let list = server.page("/dashboards").await;
    assert!(list.body.contains("href=\"/dashboards/ops\""));
    assert!(
        list.body.contains("Work &lt;overview&gt;"),
        "titles are escaped"
    );
    assert!(list.body.contains("6 widgets"));
    assert!(
        list.body.contains("href=\"/dashboard\""),
        "the live dashboard is in the list too"
    );
    assert!(
        list.body.contains("class=\"dash-thumb-art\""),
        "a picture of the layout"
    );

    let page = server.page("/dashboards/ops").await;
    assert_eq!(page.status, 200);
    let body = &page.body;
    assert!(body.contains("Open issues") && body.contains("By project"));
    assert!(body.contains("<p class=\"widget-value\">3</p>"), "{body}");
    assert!(body.contains("<ul class=\"dash-hbars\""), "{body}");
    assert!(
        body.contains("href=\"/p/WEB/1\""),
        "the table links to the issue"
    );
    assert!(body.contains("Fix &lt;login&gt;"), "cells are escaped");
    assert!(!body.contains("Fix <login>"));
    assert!(body.contains("This widget cannot be shown"));
    assert!(body.contains("there is no project `GONE`"));
    assert!(body.contains("Cost by day"), "the other widgets still show");
    assert!(body.contains("Nothing was reported in this time."));
    assert!(!body.contains("<script>alert"));

    let missing = server.page("/dashboards/nope").await;
    assert_eq!(missing.status, 404);

    // A stored definition that cannot be read: an error in the page, not a blank one.
    server
        .store
        .write(|tx| {
            tx.execute(
                "INSERT INTO dashboard (name, title, definition_json, created_by, created, updated)
                 VALUES ('broken', 'Broken one', ?1, 1, 1, 1)",
                [
                    json!({"name": "broken", "title": "Broken one", "widgets": [{"type": "pie"}]})
                        .to_string(),
                ],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let broken = server.page("/dashboards/broken").await;
    assert_eq!(broken.status, 200);
    assert!(broken.body.contains("Broken one"));
    assert!(broken.body.contains("role=\"alert\""));
    assert!(
        broken
            .body
            .contains("this dashboard&#39;s definition is not valid")
            || broken
                .body
                .contains("this dashboard's definition is not valid")
    );
    assert!(broken.body.contains("widgets[0]"));
    let (status, data) = server
        .api("GET", "/dashboards/broken/data", Value::Null)
        .await;
    assert_eq!(status, 200);
    assert!(data["error"].as_str().unwrap().contains("not valid"));
    assert_eq!(data["widgets"], json!([]));
    server.shutdown().await;
}
