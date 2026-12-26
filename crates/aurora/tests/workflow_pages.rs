//! The workflow pages: checking and saving a definition from its text and from
//! its fields, the messages of a broken one, the switch, the pause, the import
//! of a template, escaping, and that a form from another site is refused.

use std::net::SocketAddr;

use aurora_store::Store;
use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::test_definitions::{self, NewTestDefinition};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const PASSWORD: &str = "Correct-Horse-Battery-9";
const MEMBER_KEY: &str = "aur_member_of_the_move_rule_test_only";

struct Resp {
    status: u16,
    head: String,
    body: String,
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
    let status = head.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap();
    Resp {
        status,
        head: head.to_string(),
        body: body.to_string(),
    }
}

fn encode(fields: &[(&str, &str)]) -> String {
    let enc = |text: &str| -> String {
        text.bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' {
                    char::from(b).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect()
    };
    fields
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

struct Server {
    addr: SocketAddr,
    cookie: String,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<anyhow::Result<()>>>,
    store: Store,
    _dir: tempfile::TempDir,
}

impl Server {
    /// A signed-in owner, the projects WEB and OTH and an agent in both.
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
            .head
            .lines()
            .find_map(|l| l.strip_prefix("set-cookie: "))
            .and_then(|c| c.split(';').next())
            .unwrap()
            .to_string();
        let server = Server {
            addr,
            cookie,
            stop: Some(stop),
            task: Some(task),
            store,
            _dir: dir,
        };
        for key in ["WEB", "OTH"] {
            server
                .api("POST", "/projects", json!({"key": key, "name": key}))
                .await;
        }
        let agent = json!({"name": "bot", "command": "x", "projects": ["WEB", "OTH"],
                           "on_assign": false, "on_mention": false});
        let (status, body) = server.api("POST", "/agents", agent).await;
        assert_eq!(status, 201, "{body}");
        server
    }

    async fn api(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let text = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let resp = send(
            self.addr,
            method,
            &format!("/api/v1{path}"),
            &[
                ("Cookie", &self.cookie),
                ("X-Requested-With", "aurora"),
                ("Content-Type", "application/json"),
            ],
            &text,
        )
        .await;
        (
            resp.status,
            serde_json::from_str(&resp.body).unwrap_or(Value::Null),
        )
    }

    async fn page(&self, path: &str) -> Resp {
        send(self.addr, "GET", path, &[("Cookie", &self.cookie)], "").await
    }

    async fn post_from(&self, origin: &str, path: &str, fields: &[(&str, &str)]) -> Resp {
        send(
            self.addr,
            "POST",
            path,
            &[
                ("Cookie", &self.cookie),
                ("Origin", origin),
                ("Content-Type", "application/x-www-form-urlencoded"),
            ],
            &encode(fields),
        )
        .await
    }

    async fn post(&self, path: &str, fields: &[(&str, &str)]) -> Resp {
        self.post_from("http://localhost", path, fields).await
    }

    async fn shutdown(mut self) {
        let _ = self.stop.take().unwrap().send(());
        self.task.take().unwrap().await.unwrap().unwrap();
    }
}

fn definition(agent: &str) -> Value {
    json!({
        "name": "build",
        "budget": { "max_runs_per_day": 5 },
        "nodes": [{ "key": "a", "role": "Builder", "agent": agent }],
        "links": [{ "key": "start", "on": "issue.created",
                    "action": { "kind": "start_node" }, "to": "a" }]
    })
}

#[tokio::test]
async fn a_definition_is_checked_and_saved_from_its_text_and_its_fields() {
    let server = Server::start().await;
    let list = server.page("/p/WEB/workflows").await;
    assert_eq!(list.status, 200);
    assert!(list.body.contains("No workflows yet"));
    let import = server.page("/p/WEB/workflow-import").await;
    // The tiles: on the empty list, and behind "Change" when setting one up.
    for body in [&list.body, &import.body] {
        for part in [
            "href=\"/p/WEB/workflow-import?template=starter\"",
            "<strong>Starter</strong>",
            "title=\"Builder, Validator, Tester\">+3</span>",
            "href=\"/p/WEB/workflow-import?template=batch-check\"",
            "<strong>Batch check</strong>",
            "href=\"/p/WEB/workflow-new\"",
            "href=\"/p/WEB/workflow-import?file=1\"",
        ] {
            assert!(body.contains(part), "{part}: {body}");
        }
    }
    // One row for each role, and the project's agents to pick from.
    for part in [
        "name=\"role.Coordinator\"",
        "name=\"role.Tester\"",
        "<option value=\"bot\">bot</option>",
        "7 roles need an agent",
    ] {
        assert!(import.body.contains(part), "{part}: {}", import.body);
    }
    let batch = server
        .page("/p/WEB/workflow-import?template=batch-check")
        .await;
    assert!(batch.body.contains("1 role needs an agent"));
    assert!(!batch.body.contains("name=\"role.Builder\""));
    let unknown = server.page("/p/WEB/workflow-import?template=nothing").await;
    assert_eq!(unknown.status, 404, "{}", unknown.body);

    assert!(list.body.contains("An action needs no agent"));
    assert!(import.body.contains("template=card-webhook"));

    // A broken definition: every problem at once, and nothing is saved.
    let mut broken = definition("nobody");
    broken["links"][0]["on"] = json!("issue.exploded");
    let text = broken.to_string();
    let refused = server
        .post("/p/WEB/workflow-new", &[("text", &text), ("op", "save")])
        .await;
    assert_eq!(refused.status, 422);
    for path in ["nodes[0].agent", "links[0].on"] {
        assert!(refused.body.contains(path), "{path}: {}", refused.body);
    }
    let (_, none) = server
        .api("GET", "/projects/WEB/workflows", Value::Null)
        .await;
    assert_eq!(none, json!([]));

    let garbled = server
        .post("/p/WEB/workflow-new", &[("text", "{ not"), ("op", "save")])
        .await;
    assert_eq!(garbled.status, 422);
    assert!(garbled.body.contains("The text is not a definition"));
    assert!(garbled.body.contains("{ not"));

    let text = definition("bot").to_string();
    // Checking saves nothing.
    let checked = server
        .post("/p/WEB/workflow-new", &[("text", &text), ("op", "check")])
        .await;
    assert_eq!(checked.status, 200);
    assert!(checked.body.contains("All good"));
    let (_, none) = server
        .api("GET", "/projects/WEB/workflows", Value::Null)
        .await;
    assert_eq!(none, json!([]));

    let fields = [
        ("text", text.as_str()),
        ("op", "save"),
        ("request_id", "form-create"),
    ];
    for _ in 0..2 {
        let saved = server.post("/p/WEB/workflow-new", &fields).await;
        assert_eq!(saved.status, 303, "{}", saved.body);
    }

    // A changed field is written into the definition.
    let edit = [
        ("base", text.as_str()),
        ("text", text.as_str()),
        ("version", "1"),
        ("nodes.0.rights", "read, comment"),
        ("links.0.settle_seconds", "0"),
        ("op", "save"),
    ];
    let saved = server.post("/p/WEB/workflows/build", &edit).await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    let (_, now) = server
        .api("GET", "/projects/WEB/workflows/build", Value::Null)
        .await;
    assert_eq!(now["version"], 2);
    assert_eq!(
        now["definition"]["nodes"][0]["rights"],
        json!(["read", "comment"])
    );
    assert_eq!(now["definition"]["links"][0]["settle_seconds"], 0);

    // The same edit again started from an old version.
    let stale = server.post("/p/WEB/workflows/build", &edit[..4]).await;
    assert_eq!(stale.status, 200, "only a check");
    let mut stale = edit.to_vec();
    stale[3] = ("nodes.0.role", "Other");
    let stale = server.post("/p/WEB/workflows/build", &stale).await;
    assert_eq!(stale.status, 409, "{}", stale.body);

    // Both views changed: neither is dropped silently.
    let other = definition("bot").to_string().replace("Builder", "Maker");
    let both = server
        .post(
            "/p/WEB/workflows/build",
            &[
                ("base", &text),
                ("text", &other),
                ("nodes.0.role", "Third"),
                ("op", "save"),
            ],
        )
        .await;
    assert_eq!(both.status, 422);
    assert!(both.body.contains("Both the text and the fields"));

    let editor = server.page("/p/WEB/workflows/build").await;
    for part in [
        // The canvas; the sidebar's icons start with their class.
        "<svg viewBox=",
        "name=\"nodes.0.agent\"",
        "name=\"links.0.condition:new\"",
        "/api/v1/projects/WEB/workflows/build/template",
        "role=\"switch\"",
    ] {
        assert!(editor.body.contains(part), "{part}");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn both_planning_triggers_read_as_idea_approved_and_keep_their_name() {
    let server = Server::start().await;
    let definition = json!({
        "name": "build",
        "budget": { "max_runs_per_day": 5 },
        "nodes": [
            { "key": "a", "role": "Builder", "agent": "bot" },
            { "key": "plan", "role": "Planner", "agent": "bot", "rights": ["read", "plan_ideas"] }
        ],
        "links": [
            { "key": "older", "on": "idea.approved",
              "action": { "kind": "start_node" }, "to": "plan" },
            { "key": "newer", "on": "initiative.approved",
              "action": { "kind": "start_node" }, "to": "plan" },
            { "key": "build", "on": "issue.created",
              "action": { "kind": "start_node" }, "to": "a" }
        ]
    });
    let (status, body) = server
        .api(
            "POST",
            "/projects/WEB/workflows",
            json!({ "definition": definition }),
        )
        .await;
    assert_eq!(status, 201, "{body}");

    let editor = server.page("/p/WEB/workflows/build").await;
    assert!(!editor.body.contains("(unknown)"), "{}", editor.body);
    for part in [
        // Each link keeps its own name behind the one entry it is offered.
        "<option value=\"idea.approved\" selected>Idea approved</option>",
        "<option value=\"initiative.approved\" selected>Idea approved</option>",
        "data-wf-trigger=\"initiative.approved\">An idea approved</button>",
    ] {
        assert!(editor.body.contains(part), "{part}: {}", editor.body);
    }
    assert_eq!(editor.body.matches(">Idea approved</option>").count(), 2);
    let list = server.page("/p/WEB/workflows").await;
    for body in [&editor.body, &list.body] {
        assert!(!body.contains("Idea.approved"), "{body}");
        assert!(!body.contains("Initiative.approved"), "{body}");
    }

    let (text, _) = draft_of(&editor.body);
    let fields = [
        ("base", text.as_str()),
        ("text", text.as_str()),
        ("version", "1"),
        ("links.0.on", "idea.approved"),
        ("links.1.on", "initiative.approved"),
        ("nodes.0.role", "Maker"),
        ("op", "save"),
    ];
    let saved = server.post("/p/WEB/workflows/build", &fields).await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    let (_, now) = server
        .api("GET", "/projects/WEB/workflows/build", Value::Null)
        .await;
    assert_eq!(now["definition"]["links"][0]["on"], "idea.approved");
    assert_eq!(now["definition"]["links"][1]["on"], "initiative.approved");

    // With a step picked that does not plan, the trigger goes to one that does.
    let added = server
        .post(
            "/p/WEB/workflows/build",
            &[
                ("base", &text),
                ("text", &text),
                ("new.to", "a"),
                ("op", "add-trigger:initiative.approved"),
            ],
        )
        .await;
    let (_, draft) = draft_of(&added.body);
    assert_eq!(draft["links"][3]["on"], "initiative.approved");
    assert_eq!(draft["links"][3]["to"], "plan");
    server.shutdown().await;
}

#[tokio::test]
async fn a_blank_workflow_becomes_a_saved_webhook_rule_with_nothing_to_delete() {
    let server = Server::start().await;
    let page = "/p/WEB/workflow-new";

    // Empty, and it asks for what is missing without calling it wrong.
    let fresh = server.page(page).await;
    for part in [
        "Nothing here yet.",
        "Add an action or a step",
        "id=\"wf-name\"",
        "Add a step first.",
    ] {
        assert!(fresh.body.contains(part), "{part}: {}", fresh.body);
    }
    for part in [
        "To correct before it can be saved",
        "aria-invalid",
        "data-node=",
    ] {
        assert!(!fresh.body.contains(part), "{part}: {}", fresh.body);
    }
    assert_eq!(fresh.body.matches("name=\"name\"").count(), 1);
    let (text, _) = draft_of(&fresh.body);

    // Saved too early: each missing thing is said in words.
    let early = server
        .post(page, &[("base", &text), ("text", &text), ("op", "save")])
        .await;
    assert_eq!(early.status, 422);
    for part in [
        "Give the workflow a name",
        "Add an action or a step",
        "aria-invalid=\"true\"",
    ] {
        assert!(early.body.contains(part), "{part}: {}", early.body);
    }

    let add = [
        ("base", text.as_str()),
        ("text", text.as_str()),
        ("op", "add-block:send_webhook"),
    ];
    // Without a webhook there is a way on, not an empty field.
    let none = server.post(page, &add).await;
    assert_eq!(none.status, 200, "{}", none.body);
    for part in [
        "This project has no webhook yet.",
        "href=\"/p/WEB/settings/webhooks\" target=\"_blank\"",
    ] {
        assert!(none.body.contains(part), "{part}: {}", none.body);
    }
    assert!(!none.body.contains("there is no webhook named"));

    let hook = json!({"name": "board", "url": "https://hooks.example.com/a", "kinds": ["issue.*"]});
    let (status, body) = server.api("POST", "/projects/WEB/webhooks", hook).await;
    assert_eq!(status, 201, "{body}");
    let added = server.post(page, &add).await;
    assert!(added.body.contains("Give it a name before saving"));
    assert!(!added.body.contains("data-wf-missing"), "{}", added.body);
    let (text, _) = draft_of(&added.body);

    let saved = server
        .post(
            page,
            &[
                ("base", &text),
                ("text", &text),
                ("name", "Tell the board"),
                ("op", "save"),
            ],
        )
        .await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    let (_, stored) = server
        .api(
            "GET",
            "/projects/WEB/workflows/Tell%20the%20board",
            Value::Null,
        )
        .await;
    assert_eq!(
        stored["definition"]["links"][0]["action"],
        json!({ "kind": "send_webhook", "webhook": "board" })
    );
    assert_eq!(stored["definition"]["links"][0]["on"], "issue.moved");

    // The template does the same from the tiles.
    let import = server
        .post(
            "/p/WEB/workflow-import",
            &[
                ("template", "card-webhook"),
                ("webhook.card-events", "board"),
            ],
        )
        .await;
    assert_eq!(import.status, 303, "{}", import.body);
    server.shutdown().await;
}

#[tokio::test]
async fn words_in_a_number_field_are_named_and_a_refused_save_says_so() {
    let server = Server::start().await;
    let text = definition("nobody").to_string();
    let typed = [
        ("base", text.as_str()),
        ("text", text.as_str()),
        ("links.0.settle_seconds", "Kitchen screen"),
    ];
    for (op, status) in [("check", 200), ("save", 422)] {
        let mut form = typed.to_vec();
        form.push(("op", op));
        let page = server.post("/p/WEB/workflow-new", &form).await;
        assert_eq!(page.status, status, "{}", page.body);
        for part in [
            "Wait first must be a number",
            "unknown agent",
            "id=\"wf-links.0.settle_seconds-error\"",
            "aria-invalid=\"true\"",
            "value=\"Kitchen screen\"",
            "Empty: waits 120 seconds. 0: no wait.",
            "placeholder=\"120\"",
        ] {
            assert!(page.body.contains(part), "{part}: {}", page.body);
        }
        assert!(!page.body.contains("invalid type"), "{}", page.body);
        assert_eq!(
            page.body.contains("<h3>Not saved</h3>"),
            op == "save",
            "{}",
            page.body
        );
    }
    let (_, none) = server
        .api("GET", "/projects/WEB/workflows", Value::Null)
        .await;
    assert_eq!(none, json!([]));
    server.shutdown().await;
}

#[tokio::test]
async fn a_condition_is_set_from_lines_and_a_deeper_one_stays_text() {
    let server = Server::start().await;
    let page = "/p/WEB/workflow-new";
    let text = definition("bot").to_string();
    let post = async |text: &str, extra: &[(&str, &str)]| {
        let mut fields = vec![
            ("base", text),
            ("text", text),
            ("op", "check"),
            ("cond:links.0.condition", "0"),
        ];
        for (name, value) in extra {
            match fields.iter_mut().find(|f| f.0 == *name) {
                Some(field) => field.1 = value,
                None => fields.push((name, value)),
            }
        }
        let answer = server.post(page, &fields).await;
        assert_eq!(answer.status, 200, "{}", answer.body);
        answer.body
    };

    let body = post(&text, &[("links.0.condition:new", "priority")]).await;
    let (text, now) = draft_of(&body);
    let first = json!({ "field": "priority", "op": "eq", "value": "urgent" });
    assert_eq!(now["links"][0]["condition"], first);
    for part in [
        "name=\"links.0.condition:0:not\"",
        "name=\"links.0.condition:0:value\"",
        "name=\"links.0.condition:new\"",
    ] {
        assert!(body.contains(part), "{part}: {body}");
    }

    let line: [(&str, &str); 4] = [
        ("cond:links.0.condition", "1"),
        ("links.0.condition:0:field", "priority"),
        ("links.0.condition:0:op", "eq"),
        ("links.0.condition:0:value", "urgent"),
    ];
    let mut add = line.to_vec();
    add.push(("links.0.condition:new", "title"));
    let (text, now) = draft_of(&post(&text, &add).await);
    let second = json!({ "field": "title", "op": "eq", "value": "" });
    assert_eq!(
        now["links"][0]["condition"],
        json!({ "all": [first, second] })
    );

    let mut join = line.to_vec();
    join[0].1 = "2";
    join.extend([
        ("links.0.condition:mode", "any"),
        ("links.0.condition:1:field", "title"),
        ("links.0.condition:1:op", "contains"),
        ("links.0.condition:1:value", "fix"),
        ("links.0.condition:1:not", "yes"),
    ]);
    let body = post(&text, &join).await;
    let (_, now) = draft_of(&body);
    let second = json!({ "field": "title", "op": "contains", "value": "fix" });
    assert_eq!(
        now["links"][0]["condition"],
        json!({ "any": [first, { "not": second }] })
    );
    assert!(body.contains("Any of these"), "{body}");

    let mut deep = definition("bot");
    deep["links"][0]["condition"] = json!({ "all": [{ "any": [first] }] });
    let body = post(&deep.to_string(), &[]).await;
    assert!(body.contains("name=\"links.0.condition\""), "{body}");
    assert!(!body.contains("links.0.condition:new"), "{body}");
    assert_eq!(draft_of(&body).1, deep);
    server.shutdown().await;
}

#[tokio::test]
async fn how_a_step_ended_is_one_choice_and_a_problem_opens_its_line() {
    let server = Server::start().await;
    let mut def = definition("bot");
    def["nodes"][0]["batch"] = json!({ "mode": "count" });
    let start = def["links"][0].take();
    def["links"] = json!([start, { "key": "again", "from": "a", "on": "run.finished",
        "action": { "kind": "comment", "text": "Look at it." },
        "condition": { "field": "run_outcome", "op": "eq", "value": "failed" } }]);
    let text = def.to_string();
    let check = async |ending: &str| {
        let fields = [
            ("base", text.as_str()),
            ("text", &text),
            ("op", "check"),
            ("cond:links.1.condition", "1"),
            ("links.1.condition:ending", ending),
        ];
        let answer = server.post("/p/WEB/workflow-new", &fields).await;
        assert_eq!(answer.status, 200, "{}", answer.body);
        answer.body
    };

    let body = check("failed").await;
    assert_eq!(draft_of(&body).1["links"][1], def["links"][1]);
    let picked = "name=\"links.1.condition:ending\" value=\"failed\" checked";
    assert!(body.contains(picked), "{body}");
    // The choice stands for the line, which is not shown a second time.
    assert!(!body.contains("links.1.condition:0:field"), "{body}");
    // Asked of what follows a step only.
    assert!(!body.contains("links.0.condition:ending"), "{body}");
    assert!(body.contains("data-row=\"batch\" open"), "{body}");
    assert!(!body.contains("data-row=\"scope\" open"), "{body}");

    let (_, now) = draft_of(&check("success").await);
    assert_eq!(now["links"][1]["condition"]["value"], "success");
    let (_, now) = draft_of(&check("").await);
    assert!(now["links"][1].get("condition").is_none(), "{now}");
    server.shutdown().await;
}

#[tokio::test]
async fn positions_are_saved_with_the_page_and_change_no_version() {
    let server = Server::start().await;
    let text = definition("bot").to_string();
    let layout = r#"{"a":[320,-40],"":[0,0]}"#;
    let saved = server
        .post(
            "/p/WEB/workflow-new",
            &[("text", &text), ("layout", layout), ("op", "save")],
        )
        .await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    let stored = || server.api("GET", "/projects/WEB/workflows/build", Value::Null);
    assert_eq!(stored().await.1["layout"]["a"], json!([320, -40]));
    let editor = server.page("/p/WEB/workflows/build").await;
    assert!(
        editor.body.contains("translate(320 -40)"),
        "{}",
        editor.body
    );

    let draft = [
        ("base", text.as_str()),
        ("text", text.as_str()),
        ("version", "1"),
        ("op", "save"),
    ];
    let page = "/p/WEB/workflows/build";
    let mut fields = draft.to_vec();
    fields.push(("layout", r#"{"a":[10,20]}"#));
    let moved = server.post(page, &fields).await;
    assert_eq!(moved.status, 303, "{}", moved.body);
    let now = stored().await.1;
    assert_eq!(
        (&now["version"], &now["layout"]["a"]),
        (&json!(1), &json!([10, 20]))
    );

    // A post without positions leaves them; a rename in the fields keeps them.
    let kept = server.post(page, &draft).await;
    assert_eq!(kept.status, 303, "{}", kept.body);
    assert_eq!(stored().await.1["layout"]["a"], json!([10, 20]));
    let mut fields = draft.to_vec();
    fields.push(("nodes.0.key", "make"));
    let renamed = server.post(page, &fields).await;
    assert_eq!(renamed.status, 303, "{}", renamed.body);
    let now = stored().await.1;
    assert_eq!(now["layout"], json!({ "make": [10, 20] }));
    server.shutdown().await;
}

/// The value of the named hidden field or the content of the text box `text`.
fn draft_of(body: &str) -> (String, Value) {
    let after = body.split_once("name=\"text\"").expect("a text box").1;
    let inside = after.split_once('>').unwrap().1;
    let text = inside.split_once("</textarea>").unwrap().0;
    let text = text
        .trim_start_matches('\n')
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    let value = serde_json::from_str(&text).expect("JSON in the text box");
    (text, value)
}

#[tokio::test]
async fn nodes_and_links_are_changed_by_buttons_and_the_text_follows() {
    let server = Server::start().await;
    let page = "/p/WEB/workflow-new";
    let mut text = definition("bot").to_string();
    let mut now = Value::Null;
    // Each step posts the draft the step before answered with.
    let steps: [&[(&str, &str)]; 6] = [
        &[("op", "add-node"), ("new.node", "test")],
        &[
            ("op", "add-link"),
            ("new.from", "a"),
            ("new.to", "test"),
            ("new.on", ""),
        ],
        // Renaming: the links follow.
        &[("op", "check"), ("nodes.0.key", "make")],
        &[("op", "node-earlier:1")],
        &[("op", "add-node"), ("new.node", "<i>x</i>")],
        &[("op", "delete-node:2")],
    ];
    for (step, extra) in steps.iter().enumerate() {
        let mut fields = vec![("base", text.as_str()), ("text", text.as_str())];
        fields.extend_from_slice(extra);
        let answer = server.post(page, &fields).await;
        assert_eq!(answer.status, 200, "step {step}: {}", answer.body);
        assert!(!answer.body.contains("<i>x</i>"), "step {step}");
        // A node no link reaches is reported at once.
        assert_eq!(
            answer.body.contains("To correct before it can be saved"),
            step == 0 || step == 4,
            "step {step}: {}",
            answer.body
        );
        (text, now) = draft_of(&answer.body);
    }
    assert_eq!(now["nodes"][0]["key"], "test");
    assert_eq!(now["nodes"][1]["key"], "make");
    assert_eq!(now["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(now["links"][0]["to"], "make");
    assert_eq!(now["links"][1]["from"], "make");
    assert_eq!(now["links"][1]["to"], "test");

    // Nothing was saved on the way; saving stores what the text shows.
    let (_, none) = server
        .api("GET", "/projects/WEB/workflows", Value::Null)
        .await;
    assert_eq!(none, json!([]));
    let saved = server
        .post(page, &[("base", &text), ("text", &text), ("op", "save")])
        .await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    let (_, stored) = server
        .api("GET", "/projects/WEB/workflows/build", Value::Null)
        .await;
    assert_eq!(stored["definition"]["links"][1]["from"], "make");
    assert_eq!(stored["definition"]["nodes"][0]["key"], "test");

    let editor = server.page("/p/WEB/workflows/build").await;
    for part in [
        "value=\"add-node\"",
        "value=\"add-trigger:issue.created\"",
        "value=\"delete-node:1\"",
        "value=\"delete-link:1\"",
        "data-node=\"make\"",
    ] {
        assert!(editor.body.contains(part), "{part}");
    }

    // A button cannot drop what was typed into the text.
    let other = text.replace("Builder", "Maker");
    let both = server
        .post(
            "/p/WEB/workflows/build",
            &[
                ("base", &text),
                ("text", &other),
                ("nodes.0.role", "Third"),
                ("op", "delete-link:0"),
            ],
        )
        .await;
    assert_eq!(both.status, 422);
    assert!(both.body.contains("Both the text and the fields"));

    // Signed out, no page shows and no button acts.
    for path in ["/p/WEB/workflows", "/p/WEB/workflows/build", page] {
        let out = send(server.addr, "GET", path, &[], "").await;
        assert_ne!(out.status, 200, "{path}");
        assert!(!out.body.contains("Builder"), "{path}");
    }
    let foreign = server
        .post_from("http://elsewhere.example", page, &[("op", "add-node")])
        .await;
    assert_eq!(foreign.status, 403);
    server.shutdown().await;
}

#[tokio::test]
async fn action_blocks_are_added_connected_edited_and_saved() {
    let server = Server::start().await;
    let page = "/p/WEB/workflow-new";
    let mut text = json!({ "name": "rules", "budget": { "max_runs_per_day": 5 } }).to_string();
    let steps: [&[(&str, &str)]; 4] = [
        &[("op", "add-block:comment")],
        &[("op", "add-block:start_agent")],
        &[
            ("op", "add-link"),
            ("new.from", "block:comment"),
            ("new.to", "block:start-agent"),
        ],
        &[
            ("op", "check"),
            ("links.0.action.text", "Moved."),
            ("links.1.action.message", "Review it."),
        ],
    ];
    let mut body = String::new();
    for (step, extra) in steps.iter().enumerate() {
        let mut fields = vec![("base", text.as_str()), ("text", text.as_str())];
        fields.extend_from_slice(extra);
        let answer = server.post(page, &fields).await;
        assert_eq!(answer.status, 200, "step {step}: {}", answer.body);
        (text, _) = draft_of(&answer.body);
        body = answer.body;
    }
    assert!(body.contains("All good"), "{body}");
    for part in [
        "data-wf-block=\"start_agent\"",
        "value=\"add-block:assign\"",
        "data-node=\"block:comment\"",
        "data-handle=\"block:start-agent\"",
        // The arrow of the chain, and the fields of each block.
        "data-from=\"block:comment\" data-to=\"block:start-agent\"",
        "data-title=\"Action start-agent\"",
        "name=\"links.1.after\"",
        "name=\"links.1.action.agent\"",
        "name=\"links.1.action.message\"",
        "Delete action",
        // The menu and a block's own choice group the kinds alike.
        "<div role=\"heading\" id=\"wf-add-block-0\">Card actions</div>",
        "<div role=\"heading\" id=\"wf-add-block-3\">Other actions</div>",
        "<optgroup label=\"Card actions\">",
        "<optgroup label=\"Other actions\">",
    ] {
        assert!(body.contains(part), "{part}: {body}");
    }
    // A chained block is offered neither of the two that cannot be chained.
    for absent in [
        "<option value=\"require_tests\"",
        "<option value=\"refuse_move\"",
    ] {
        assert!(!body.contains(absent), "{absent}: {body}");
    }

    // Saving through the form, with every block's position, keeps the blocks.
    let layout = r#"{"block:comment":[10,20],"block:start-agent":[10,220],"block:gone":[0,0]}"#;
    let saved = server
        .post(
            page,
            &[
                ("base", &text),
                ("text", &text),
                ("layout", layout),
                ("links.0.from", ""),
                ("links.0.action.kind", "comment"),
                ("links.0.action.text", "Moved."),
                ("links.1.after", "comment"),
                ("links.1.action.kind", "start_agent"),
                ("links.1.action.agent", "bot"),
                ("links.1.action.message", "Review it."),
                ("links.1.action.context", ""),
                ("op", "save"),
            ],
        )
        .await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    let stored = || server.api("GET", "/projects/WEB/workflows/rules", Value::Null);
    let now = stored().await.1;
    assert_eq!(
        now["definition"]["links"][1],
        json!({ "key": "start-agent", "after": "comment", "condition": {},
                "requires_confirmation": false,
                "action": { "kind": "start_agent", "agent": "bot", "message": "Review it." } })
    );
    assert_eq!(
        now["layout"],
        json!({ "block:comment": [10, 20], "block:start-agent": [10, 220] })
    );

    // A renamed block keeps its place and its follower.
    let (text, _) = draft_of(&server.page("/p/WEB/workflows/rules").await.body);
    let renamed = server
        .post(
            "/p/WEB/workflows/rules",
            &[
                ("base", &text),
                ("text", &text),
                ("version", "1"),
                ("links.0.key", "note"),
                ("op", "save"),
            ],
        )
        .await;
    assert_eq!(renamed.status, 303, "{}", renamed.body);
    let now = stored().await.1;
    assert_eq!(now["definition"]["links"][1]["after"], "note");
    assert_eq!(now["layout"]["block:note"], json!([10, 20]));
    server.shutdown().await;
}

#[tokio::test]
async fn the_switch_the_pause_and_the_import_work_from_the_pages() {
    let server = Server::start().await;
    let (status, body) = server
        .api(
            "POST",
            "/projects/WEB/workflows",
            json!({"definition": definition("bot")}),
        )
        .await;
    assert_eq!(status, 201, "{body}");

    let toggle = "/p/WEB/workflows/build/toggle";
    let foreign = server
        .post_from("http://elsewhere.example", toggle, &[("enabled", "yes")])
        .await;
    assert_eq!(foreign.status, 403);
    let listing = server.page("/p/WEB/workflows").await;
    assert!(listing.body.contains(r#"name="from_list" value="true""#));
    for (enabled, done, checked) in [("yes", "on", "true"), ("no", "off", "false")] {
        let changed = server
            .post(toggle, &[("enabled", enabled), ("from_list", "true")])
            .await;
        assert_eq!(changed.status, 303, "{}", changed.body);
        let path = format!("/p/WEB/workflows?done={done}");
        assert!(
            changed
                .head
                .lines()
                .any(|line| line == format!("location: {path}"))
        );
        let listing = server.page(&path).await;
        assert!(
            listing
                .body
                .contains(&format!("aria-checked=\"{checked}\""))
        );
        assert!(listing.body.contains(r#"href="/p/WEB/workflows/build""#));
    }
    let on = server.post(toggle, &[("enabled", "yes")]).await;
    assert_eq!(on.status, 303, "{}", on.body);
    assert!(
        on.head
            .lines()
            .any(|line| line == "location: /p/WEB/workflows/build?done=on")
    );
    let (status, _) = server
        .api(
            "POST",
            "/projects/WEB/workflows/build/pause",
            json!({"reason": "<b>hold on</b>"}),
        )
        .await;
    assert_eq!(status, 200);
    let page = server.page("/p/WEB/workflows/build").await;
    assert!(page.body.contains("aria-checked=\"true\""));
    assert!(page.body.contains("Paused"));
    assert!(page.body.contains("&lt;b&gt;hold on&lt;/b&gt;"));
    assert!(!page.body.contains("<b>hold on</b>"));

    let mut hostile = definition("bot");
    hostile["nodes"][0]["message"] = json!("</textarea><script>alert(1)</script>");
    hostile["nodes"][0]["key"] = json!("<img src=x>");
    let text = hostile.to_string();
    let checked = server
        .post("/p/WEB/workflow-new", &[("text", &text), ("op", "check")])
        .await;
    assert!(!checked.body.contains("<script>alert"), "{}", checked.body);
    assert!(!checked.body.contains("<img src=x>"));

    let import = "/p/OTH/workflow-import";
    let (_, template) = server
        .api("GET", "/projects/WEB/workflows/build/template", Value::Null)
        .await;
    let template = template.to_string();
    // The export link of the page: a plain download with the session.
    let download = server
        .page("/api/v1/projects/WEB/workflows/build/template")
        .await;
    assert_eq!(download.status, 200, "{}", download.body);
    let unmapped = server.post(import, &[("template", &template)]).await;
    assert_eq!(unmapped.status, 422, "{}", unmapped.body);
    assert!(unmapped.body.contains("Builder"));
    let done = server
        .post(
            import,
            &[("template", &template), ("roles", "Builder = bot\r\n")],
        )
        .await;
    assert_eq!(done.status, 303, "{}", done.body);
    let (_, copy) = server
        .api("GET", "/projects/OTH/workflows/build", Value::Null)
        .await;
    assert_eq!(copy["enabled"], false);

    // A file goes through its own page first: nothing is made until the roles
    // are picked, and a text that is no template is said to be none.
    let picked = server
        .post(import, &[("template", &template), ("step", "roles")])
        .await;
    assert_eq!(picked.status, 200, "{}", picked.body);
    assert!(picked.body.contains("name=\"role.Builder\""));
    let garbled = server
        .post(import, &[("template", "{ not"), ("step", "roles")])
        .await;
    assert_eq!(garbled.status, 422);
    assert!(garbled.body.contains("The file is not a template"));
    assert!(garbled.body.contains("{ not"));

    // A newer version: offered with its changes, made only when sent again.
    let mut newer: Value = serde_json::from_str(&template).unwrap();
    newer["version"] = json!(9);
    newer["workflow"]["budget"]["max_runs_per_day"] = json!(7);
    let newer = newer.to_string();
    let offered = server
        .post(
            import,
            &[
                ("template", newer.as_str()),
                ("name", "build"),
                ("role.Builder", "bot"),
                ("request_id", "form-offer-1"),
            ],
        )
        .await;
    assert_eq!(offered.status, 200, "{}", offered.body);
    for part in [
        "Update build",
        "Runs a day, at most",
        "Update to version 9",
        "name=\"update\" value=\"1\"",
    ] {
        assert!(offered.body.contains(part), "{part}: {}", offered.body);
    }
    let updated = server
        .post(
            import,
            &[
                ("template", newer.as_str()),
                ("name", "build"),
                ("roles", "Builder = bot"),
                ("update", "1"),
                ("request_id", "form-offer-2"),
            ],
        )
        .await;
    assert_eq!(updated.status, 303, "{}", updated.body);
    let (_, copy) = server
        .api("GET", "/projects/OTH/workflows/build", Value::Null)
        .await;
    assert_eq!(copy["definition"]["budget"]["max_runs_per_day"], 7);

    let roles = [
        "Coordinator",
        "Planner",
        "Splitter",
        "Dispatcher",
        "Builder",
        "Validator",
        "Tester",
    ]
    .map(|role| format!("{role} = bot"))
    .join("\n");
    let starter = server
        .post(import, &[("template", "starter"), ("roles", &roles)])
        .await;
    assert_eq!(starter.status, 303, "{}", starter.body);
    server.shutdown().await;
}

#[tokio::test]
async fn a_trigger_on_a_completed_initiative_is_a_card_maker_with_no_from() {
    let server = Server::start().await;
    let page = "/p/WEB/workflow-new";
    let text = definition("bot").to_string();
    let added = server
        .post(
            page,
            &[
                ("base", &text),
                ("text", &text),
                ("op", "add-trigger:initiative.completed"),
            ],
        )
        .await;
    assert_eq!(added.status, 200, "{}", added.body);
    let (_, now) = draft_of(&added.body);
    let link = &now["links"][1];
    assert_eq!(link["on"], "initiative.completed");
    assert_eq!(link["action"]["kind"], "create_card");
    assert_eq!(link["to"], "a");
    assert!(link.get("from").is_none(), "{link}");

    // The page says it in words, offers the step and the card's fields, has no
    // "When" step to pick, and carries no inline style or script of its own
    // for it. The empty title and column are reported before saving.
    let body = &added.body;
    for part in [
        "An initiative completed",
        "Title of the new card",
        "Description of the new card",
        "links.1.to",
        "initiative completed",
    ] {
        assert!(body.contains(part), "{part}");
    }
    assert!(!body.contains("name=\"links.1.from\""), "{body}");
    assert!(body.contains("To correct before it can be saved"));
    assert!(!body.contains(" onclick="), "{body}");
    server.shutdown().await;
}

fn blocks(name: &str) -> Value {
    json!({
        "name": name,
        "links": [
            { "key": "note", "on": "issue.created",
              "condition": { "field": "title", "op": "contains", "value": "bug" },
              "action": { "kind": "comment", "text": "{issue} {title} <{rule}>" } },
            { "key": "free", "after": "note",
              "action": { "kind": "assign", "assignee_id": null } },
            { "key": "late", "after": "free", "requires_confirmation": true,
              "action": { "kind": "comment", "text": "later" } }
        ]
    })
}

async fn count(server: &Server, path: &str) -> usize {
    let (status, body) = server.api("GET", path, Value::Null).await;
    assert_eq!(status, 200, "{body}");
    body.as_array()
        .or_else(|| body["events"].as_array())
        .unwrap_or_else(|| panic!("a list: {body}"))
        .len()
}

#[tokio::test]
async fn a_dry_run_says_what_the_blocks_would_do_and_changes_nothing() {
    let server = Server::start().await;
    let (status, body) = server
        .api(
            "POST",
            "/projects/WEB/workflows",
            json!({"definition": blocks("rules")}),
        )
        .await;
    assert_eq!(status, 201, "{body}");
    for title in ["a bug", "a wish"] {
        new_issue(&server, title).await;
    }
    let events = count(&server, "/events?limit=200").await;
    let try_it = async |body: Value| {
        server
            .api("POST", "/projects/WEB/workflow-dry-run", body)
            .await
    };

    let (status, run) = try_it(json!({"workflow": "rules", "issue": 1})).await;
    assert_eq!(status, 200, "{run}");
    let link = &run["links"][0];
    assert_eq!(link["matches"], true, "{run}");
    assert_eq!(link["actions"][0]["rendered"], "WEB-1 a bug <rules>");
    assert_eq!(link["actions"][1]["action"]["kind"], "assign");
    assert_eq!(link["actions"][2]["requires_confirmation"], true);
    assert!(run["notes"][0].as_str().unwrap().contains("off"), "{run}");

    let (_, run) = try_it(json!({"definition": blocks("draft"), "issue": 2})).await;
    assert_eq!(run["links"][0]["matches"], false, "{run}");
    assert_eq!(run["links"][0]["actions"], json!([]));

    let (_, list) = server.api("GET", "/events?limit=200", Value::Null).await;
    let created = list
        .as_array()
        .or_else(|| list["events"].as_array())
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "issue.created")
        .unwrap()["id"]
        .clone();
    let (status, run) = try_it(json!({"workflow": "rules", "event_id": created})).await;
    assert_eq!(status, 200, "{run}");
    assert_eq!(run["links"][0]["matches"], true, "{run}");

    for (body, want) in [
        (json!({"workflow": "rules"}), 422),
        (json!({"workflow": "rules", "issue": 99}), 404),
        (json!({"workflow": "none", "issue": 1}), 404),
        (
            json!({"workflow": "rules", "link": "free", "issue": 1}),
            422,
        ),
        (
            json!({"definition": {"name": "x", "links": []}, "issue": 1}),
            422,
        ),
    ] {
        let (status, answer) = try_it(body.clone()).await;
        assert_eq!(status, want, "{body} {answer}");
    }

    let editor = server.page("/p/WEB/workflows/rules").await;
    assert!(editor.body.contains("href=\"/p/WEB/workflows/rules/test\""));
    let empty = server.page("/p/WEB/workflows/rules/test").await;
    assert_eq!(empty.status, 200);
    let page = server
        .page("/p/WEB/workflows/rules/test?issue=1&event=")
        .await;
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("would act"), "{}", page.body);
    assert!(page.body.contains("WEB-1 a bug &lt;rules&gt;"));
    let missing = server
        .page("/p/WEB/workflows/rules/test?issue=99&event=")
        .await;
    assert_eq!(missing.status, 404);
    assert!(missing.body.contains("There is no card WEB-99."));
    assert!(missing.body.contains("value=\"99\""), "{}", missing.body);
    let blank = server
        .page("/p/WEB/workflows/rules/test?issue=&event=")
        .await;
    assert_eq!(blank.status, 422);
    assert!(blank.body.contains("Give a card number to try."));
    let by_key = server.page("/p/WEB/workflows/rules/test?issue=web-1").await;
    assert!(by_key.body.contains("would act"), "{}", by_key.body);

    assert_eq!(count(&server, "/events?limit=200").await, events);
    server.shutdown().await;
}

#[tokio::test]
async fn the_rule_firing_log_is_readable_on_the_workflows_page() {
    let server = Server::start().await;
    let none = server.page("/p/WEB/workflows").await;
    assert!(!none.body.contains("Rule firing log"));
    // This server runs without the consumers.
    server
        .store
        .write(|tx| {
            aurora_store::workflow_engine::register_consumer(tx, aurora_store::now_millis())
        })
        .await
        .unwrap();
    let rule = json!({"name": "greet <all>", "trigger": "issue.created",
                      "actions": [{"kind": "comment", "text": "hello"}]});
    let (status, body) = server.api("POST", "/projects/WEB/automations", rule).await;
    assert_eq!(status, 201, "{body}");
    new_issue(&server, "one").await;
    server
        .store
        .write(|tx| {
            let now = aurora_store::now_millis();
            while aurora_store::workflow_engine::step(tx, now, &NoAgents)?.more {}
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(count(&server, "/projects/WEB/automation-firings").await, 1);
    let list = server.page("/p/WEB/workflows").await;
    assert_eq!(list.status, 200);
    assert!(list.body.contains("Rule firing log"), "{}", list.body);
    assert!(list.body.contains("greet &lt;all&gt;"));
    assert!(list.body.contains("data-outcome=\"fired\""));
    // The rule stays in the list above the log.
    let older = server.page("/p/WEB/workflows?before=1").await;
    assert_eq!(older.status, 200);
    assert!(!older.body.contains("data-outcome=\"fired\""));
    server.shutdown().await;
}

#[tokio::test]
async fn a_card_waiting_for_its_team_says_so_and_the_editor_offers_the_cards_team() {
    let server = Server::start().await;
    // This server runs without the consumers.
    server
        .store
        .write(|tx| {
            aurora_store::workflow_engine::register_consumer(tx, aurora_store::now_millis())
        })
        .await
        .unwrap();
    new_issue(&server, "one").await;
    let (_, columns) = server
        .api("GET", "/projects/WEB/columns", Value::Null)
        .await;
    let todo = columns
        .as_array()
        .and_then(|all| all.iter().find(|c| c["state_type"] == "unstarted"))
        .map(|c| c["id"].clone())
        .expect("an unstarted column");
    let definition = json!({"name": "todo", "budget": {"max_runs_per_day": 5}, "links": [
        {"key": "go", "on": "issue.moved", "settle_seconds": 0,
         "action": {"kind": "start_agent", "agent": "@card"}}]});
    let (status, body) = server
        .api(
            "POST",
            "/projects/WEB/workflows",
            json!({ "definition": definition }),
        )
        .await;
    assert_eq!(status, 201, "{body}");
    let (status, body) = server
        .api("POST", "/projects/WEB/workflows/todo/enable", json!({}))
        .await;
    assert_eq!(status, 200, "{body}");
    let editor = server.page("/p/WEB/workflows/todo").await;
    assert!(editor.body.contains("start the card"), "{}", editor.body);
    assert!(editor.body.contains("The card&#39;s team") || editor.body.contains("The card's team"));

    let (status, body) = server
        .api(
            "POST",
            "/projects/WEB/issues/1/move",
            json!({ "column_id": todo }),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    server
        .store
        .write(|tx| {
            let now = aurora_store::now_millis();
            while aurora_store::workflow_engine::step(tx, now, &NoAgents)?.more {}
            Ok(())
        })
        .await
        .unwrap();
    let card = server.page("/p/WEB/1").await;
    assert!(
        card.body.contains("id=\"upcoming-starts\""),
        "{}",
        card.body
    );
    assert!(card.body.contains("This card has no team"));
    server.shutdown().await;
}

/// For an engine run whose workflows start no agent.
struct NoAgents;

impl aurora_store::workflow_engine::NodeStarter for NoAgents {
    fn start_node(
        &self,
        _: &aurora_store::rusqlite::Transaction<'_>,
        _: i64,
        _: &aurora_store::workflow_engine::StartNode<'_>,
    ) -> Result<aurora_store::runs::Created, aurora_store::StoreError> {
        unreachable!("no block starts an agent here")
    }
}

async fn new_issue(server: &Server, title: &str) {
    let (_, mut types) = server
        .api("GET", "/projects/WEB/issue-types", Value::Null)
        .await;
    if types == json!([]) {
        let (status, made) = server
            .api("POST", "/projects/WEB/issue-types", json!({"name": "Task"}))
            .await;
        assert_eq!(status, 201, "{made}");
        types = json!([made]);
    }
    let issue = json!({"title": title, "type_id": types[0]["id"]});
    let (status, body) = server.api("POST", "/projects/WEB/issues", issue).await;
    assert_eq!(status, 201, "{body}");
}

#[tokio::test]
async fn a_block_that_requires_tests_is_added_and_edited_from_its_fields() {
    let server = Server::start().await;
    server
        .store
        .write(|tx| {
            let owner = Principal {
                user_id: 1,
                role: Role::Owner,
                scope: Scope::Write,
            };
            for name in ["unit", "lint, fast"] {
                let new = NewTestDefinition {
                    name: name.into(),
                    command: vec!["x".into()],
                    ..NewTestDefinition::default()
                };
                test_definitions::create(tx, 1, &owner, "WEB", new)?;
            }
            Ok(())
        })
        .await
        .unwrap();
    let page = "/p/WEB/workflow-new";
    let text = json!({ "name": "checks" }).to_string();
    let add = [
        ("base", text.as_str()),
        ("text", text.as_str()),
        ("op", "add-block:require_tests"),
    ];
    let added = server.post(page, &add).await;
    assert_eq!(added.status, 200, "{}", added.body);
    assert!(added.body.contains("All good"), "{}", added.body);
    for part in [
        "data-wf-block=\"require_tests\"",
        "name=\"links.0.on\"",
        "<option value=\"validation.requested\">Run now</option>",
        "name=\"pick:links.0.action.definitions\"",
        "name=\"links.0.action.definitions:unit\"",
        "name=\"links.0.action.definitions:lint, fast\"",
        "name=\"links.0.action.replace\"",
        "name=\"links.0.action.postpone_to\"",
        "name=\"links.0.action.area\"",
        "name=\"links.0.action.issue\"",
    ] {
        assert!(added.body.contains(part), "{part}: {}", added.body);
    }
    for absent in ["links.0.settle_seconds", "links.0.requires_confirmation"] {
        assert!(!added.body.contains(absent), "{absent}");
    }

    let (text, _) = draft_of(&added.body);
    let saved = server
        .post(
            page,
            &[
                ("base", &text),
                ("text", &text),
                ("pick:links.0.action.definitions", "1"),
                ("links.0.action.definitions:lint, fast", "yes"),
                ("links.0.action.definitions:unit", "yes"),
                ("links.0.action.replace", "yes"),
                ("links.0.action.postpone_to", "task_completion"),
                ("links.0.action.area", "docs"),
                ("op", "save"),
            ],
        )
        .await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    let (_, stored) = server
        .api("GET", "/projects/WEB/workflows/checks", Value::Null)
        .await;
    let link = &stored["definition"]["links"][0];
    assert_eq!(link["on"], "change.revision_added");
    assert_eq!(
        link["action"],
        json!({ "kind": "require_tests", "definitions": ["lint, fast", "unit"],
                "replace": true, "postpone_to": "task_completion", "area": "docs" })
    );
    server.shutdown().await;
}

async fn as_key(server: &Server, key: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
    let text = if body.is_null() {
        String::new()
    } else {
        body.to_string()
    };
    let bearer = format!("Bearer {key}");
    let headers = [
        ("Authorization", bearer.as_str()),
        ("Content-Type", "application/json"),
    ];
    let resp = send(server.addr, method, path, &headers, &text).await;
    (
        resp.status,
        serde_json::from_str(&resp.body).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn a_move_rule_refuses_over_pages_rest_and_mcp_and_only_the_owner_lifts_it() {
    let server = Server::start().await;
    let (status, made) = server
        .api(
            "POST",
            "/agents",
            json!({"name": "mover", "command": "x", "projects": ["WEB"], "create_key": true,
                   "on_assign": false, "on_mention": false}),
        )
        .await;
    assert_eq!(status, 201, "{made}");
    let agent = made["key"].as_str().unwrap().to_string();
    server
        .store
        .write(|tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (90, 'mel', 'human', 'member')",
                [],
            )?;
            tx.execute(
                "INSERT INTO api_key (user_id, name, prefix, key_hash, scope, created)
                 VALUES (90, 'tests', 'aur_memb', ?1, 'write', 1)",
                [format!("{:x}", Sha256::digest(MEMBER_KEY.as_bytes()))],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    new_issue(&server, "first").await;
    let (_, columns) = server
        .api("GET", "/projects/WEB/columns", Value::Null)
        .await;
    let done = columns
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["state_type"] == "completed")
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    let rule = json!({"definition": {"name": "guard", "links": [{
        "key": "closed", "on": "issue.moving",
        "condition": {"field": "to_state_type", "op": "eq", "value": "completed"},
        "action": {"kind": "refuse_move", "message": "nothing is closed today"}}]}});
    let (status, body) = server.api("POST", "/projects/WEB/workflows", rule).await;
    assert_eq!(status, 201, "{body}");
    let (status, body) = server
        .api("POST", "/projects/WEB/workflows/guard/enable", Value::Null)
        .await;
    assert_eq!(status, 200, "{body}");
    let why = "move refused: workflow \"guard\" (block \"closed\"): nothing is closed today";

    // The board page moves and creates over the API with the session.
    let (status, body) = server
        .api(
            "POST",
            "/projects/WEB/issues/1/move",
            json!({ "column_id": done }),
        )
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"], why);
    assert_eq!(body["refusal"]["rule"], "workflow");
    let (status, body) = server
        .api(
            "POST",
            "/projects/WEB/issues",
            json!({"title": "late", "column_id": done}),
        )
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"], why);

    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": "move_issue",
        "arguments": {"project": "WEB", "number": 1, "column_id": done}}});
    let (_, reply) = as_key(&server, &agent, "POST", "/mcp", call).await;
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(
        reply.to_string().contains("nothing is closed today"),
        "{reply}"
    );

    let (status, body) = as_key(
        &server,
        MEMBER_KEY,
        "POST",
        "/api/v1/projects/WEB/workflows/guard/disable",
        Value::Null,
    )
    .await;
    assert_eq!(status, 403, "{body}");
    assert!(
        body.to_string().contains("nothing is closed today"),
        "{body}"
    );
    let off = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
        "name": "disable_workflow", "arguments": {"project": "WEB", "name": "guard"}}});
    let (_, reply) = as_key(&server, MEMBER_KEY, "POST", "/mcp", off).await;
    assert_eq!(reply["result"]["isError"], true, "{reply}");

    let page = server.page("/p/WEB/workflows/guard").await;
    assert_eq!(page.status, 200);
    assert!(page.body.contains("Refuses moves:"), "{}", page.body);
    assert!(page.body.contains("What the refused mover is told"));
    let off = server
        .post("/p/WEB/workflows/guard/toggle", &[("enabled", "no")])
        .await;
    assert_eq!(off.status, 303, "{}", off.body);
    let (status, body) = server
        .api(
            "POST",
            "/projects/WEB/issues/1/move",
            json!({ "column_id": done }),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    server.shutdown().await;
}
