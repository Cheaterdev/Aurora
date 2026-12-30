//! Request ids over HTTP and MCP: every write that can take an id is
//! applied once however often it is sent.

use std::collections::BTreeSet;

use aurora::idem;
use aurora::routes::api_endpoints;
use aurora_store::Store;
use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::idea_planning::{self, Breakdown};
use aurora_store::ideas;
use aurora_store::issues::{self, MoveTarget};
use aurora_store::projects::{self, StateType};
use aurora_store::team_base::{self, NewBase};
use aurora_store::teams::Named;
use axum::http::Method;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::common;

const MISMATCH: &str = "request id was already used for a different request";

struct Resp {
    status: u16,
    headers: String,
    body: String,
}

impl Resp {
    fn replayed(&self) -> bool {
        self.headers.contains("idempotent-replay: true")
    }

    fn json(&self) -> Value {
        serde_json::from_str(self.body.trim())
            .unwrap_or_else(|_| panic!("not JSON ({}): {}", self.status, self.body))
    }
}

/// Fails with only the rows that differ between two dumps.
#[track_caller]
fn assert_unchanged(before: &str, after: &str, what: &str) {
    if before != after {
        let old: BTreeSet<&str> = before.lines().collect();
        let new: BTreeSet<&str> = after.lines().collect();
        panic!(
            "{what}\nrows gone: {:#?}\nrows new: {:#?}",
            old.difference(&new).collect::<Vec<_>>(),
            new.difference(&old).collect::<Vec<_>>()
        );
    }
}

struct Server {
    addr: std::net::SocketAddr,
    store: Store,
    runner: aurora::Runner,
    key: String,
    other_key: String,
    _dir: tempfile::TempDir,
    stop: Option<oneshot::Sender<()>>,
}

impl Server {
    async fn start() -> Server {
        let dir = tempfile::tempdir().unwrap();
        // A public URL, so the worker samples can claim runs.
        let store = Store::open_with(
            dir.path().join("test.db"),
            &aurora_store::OpenOptions {
                public_url: Some("http://127.0.0.1:9".into()),
                ..aurora_store::OpenOptions::default()
            },
        )
        .unwrap();
        let key = common::owner_key(&store).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let config = aurora::runner::RunnerConfig::for_server(
            &store,
            addr,
            aurora::runner::RunnerOptions::default(),
        );
        let runner = aurora::Runner::start(store.clone(), config).await.unwrap();
        // The samples send more calls in a minute than one key may.
        let mut security = aurora::shield::Security::default();
        security.settings.limits.api_per_key = 0;
        tokio::spawn(aurora::serve_secure(
            listener,
            store.clone(),
            async {
                let _ = stopped.await;
            },
            aurora::ShutdownHooks::new(),
            Some(runner.clone()),
            security,
        ));
        let mut server = Server {
            addr,
            runner,
            store,
            key,
            other_key: String::new(),
            _dir: dir,
            stop: Some(stop),
        };
        let user = server
            .ok("POST", "/api/v1/users", Some(json!({"name": "other"})))
            .await;
        let key = server
            .ok(
                "POST",
                "/api/v1/keys",
                Some(json!({"name": "other key", "user_id": user["id"]})),
            )
            .await;
        server.other_key = key["key"].as_str().unwrap().to_string();
        server
    }

    async fn send(
        &self,
        bearer: &str,
        method: &str,
        path: &str,
        body: Option<&Value>,
        idem: Option<&str>,
    ) -> Resp {
        let body = body.map(ToString::to_string).unwrap_or_default();
        let idem = idem
            .map(|id| format!("Idempotency-Key: {id}\r\n"))
            .unwrap_or_default();
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Authorization: Bearer {bearer}\r\n{idem}\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).await.unwrap();
        let (head, text) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
        Resp {
            status: head.split(' ').nth(1).unwrap().parse().unwrap(),
            headers: head.to_ascii_lowercase(),
            body: text.to_string(),
        }
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        idem: Option<&str>,
    ) -> Resp {
        self.send(&self.key, method, path, body, idem).await
    }

    async fn ok(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let resp = self.call(method, path, body.as_ref(), None).await;
        assert!(
            (200..300).contains(&resp.status),
            "{method} {path}: {} {}",
            resp.status,
            resp.body
        );
        serde_json::from_str(resp.body.trim()).unwrap_or(Value::Null)
    }

    /// Every row of every table a write can change, as text; the request log
    /// and the credentials' bookkeeping are left out.
    async fn dump(&self) -> String {
        self.store
            .read(|c| {
                let tables: Vec<String> = c
                    .prepare(
                        "SELECT name FROM sqlite_master WHERE type = 'table'
                         AND name NOT LIKE 'sqlite_%'
                         AND name NOT IN ('request_log', 'schema_version', 'session', 'api_key')
                         ORDER BY name",
                    )?
                    .query_map([], |r| r.get(0))?
                    .collect::<Result<_, _>>()?;
                let mut out = String::new();
                let mut dump_query = |sql: String| -> Result<(), aurora_store::StoreError> {
                    let mut stmt = c.prepare(&sql)?;
                    let columns = stmt.column_count();
                    let mut rows = stmt.query([])?;
                    while let Some(row) = rows.next()? {
                        // Names the table in a mismatch.
                        out.push_str(sql.split(" FROM ").nth(1).unwrap_or_default());
                        out.push_str(": ");
                        for i in 0..columns {
                            out.push_str(&format!("{:?}|", row.get_ref(i)?));
                        }
                        out.push('\n');
                    }
                    Ok(())
                };
                for table in tables {
                    // The server's own cursors move in the background.
                    let filter = if table == "consumer_cursor" {
                        " WHERE name NOT IN ('runner', 'validation')"
                    } else {
                        ""
                    };
                    dump_query(format!("SELECT * FROM \"{table}\"{filter}"))?;
                }
                dump_query(
                    "SELECT id, user_id, name, prefix, key_hash, scope, created, revoked
                     FROM api_key ORDER BY id"
                        .into(),
                )?;
                Ok(out)
            })
            .await
            .unwrap()
    }

    /// Waits until no launched process is still changing its run, so that
    /// database dumps taken around it are comparable. The held run of the
    /// cancel sample has no process and is not counted. While it is queued it
    /// also holds back the run queued behind it; once it is canceled that run
    /// starts, and its start is part of what this waits for.
    async fn settle_runs(&self, held: i64) {
        for _ in 0..400 {
            let active: i64 = self
                .store
                .read(move |c| {
                    Ok(c.query_row(
                        "SELECT (SELECT COUNT(*) FROM run
                         WHERE id <> ?1 AND worker_id IS NULL
                           AND (status IN ('starting', 'running')
                            OR (status = 'queued' AND not_before IS NULL
                                AND (SELECT status FROM run WHERE id = ?1)
                                    NOT IN ('queued', 'starting', 'running'))))
                         + (SELECT COUNT(*) FROM validation_run
                            WHERE state IN ('queued', 'running'))
                         + (SELECT COUNT(*) FROM team_base_build b
                            JOIN user u ON u.id = b.team_user_id
                            WHERE b.state = 'running' AND b.on_worker = 0
                              AND u.name <> 'holder')",
                        [held],
                        |r| r.get(0),
                    )?)
                })
                .await
                .unwrap();
            if active == 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("a run did not finish");
    }

    async fn request_log_rows(&self) -> i64 {
        self.store
            .read(|c| Ok(c.query_row("SELECT COUNT(*) FROM request_log", [], |r| r.get(0))?))
            .await
            .unwrap()
    }

    async fn issue_count(&self, project: &str) -> i64 {
        let list = self
            .ok(
                "GET",
                &format!("/api/v1/projects/{project}/issues?limit=1"),
                None,
            )
            .await;
        list["total"].as_i64().unwrap()
    }

    async fn mcp(&self, tool: &str, arguments: Value) -> Value {
        let message = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments},
        });
        let resp = self.call("POST", "/mcp", Some(&message), None).await;
        assert_eq!(resp.status, 200, "{}", resp.body);
        resp.json()["result"].clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.store.close_blocking();
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

fn id(value: &Value) -> i64 {
    value["id"].as_i64().unwrap()
}

/// The ids of the entities the samples act on.
struct World {
    /// The owner's chat with a team, with nothing said yet.
    chat: i64,
    /// An agent that can be the coordinator's model, and a card of TRK it
    /// proposed.
    model_agent: i64,
    proposed: i64,
    /// A cycle of TRK for the cycle samples.
    cycle: i64,
    /// One that stays planned for the card assignment samples: an open cycle
    /// takes only ready cards.
    card_cycle: i64,
    /// Idea number and proposal id of the two planned ideas.
    proposals: [(i64, i64); 2],
    /// Two approved ideas nothing was proposed for: number, requirement id and
    /// version.
    unplanned: [(i64, i64, i64); 2],
    /// An approved idea of TPL waiting for its planner, for plan again.
    waiting: i64,
    by_initiative: ByInitiative,
    /// An idea whose card is finished and the id of its confirmed evaluation.
    delivered: (i64, i64),
    dropped: i64,
    cols: Vec<i64>,
    col_order: Vec<i64>,
    col_temp: i64,
    task: i64,
    spare1: i64,
    spare2: i64,
    label_a: i64,
    label_b: i64,
    link: i64,
    comment_edit: i64,
    comment_delete: i64,
    init_patch: i64,
    init_delete: i64,
    init_sketch: i64,
    idea_requirement: i64,
    idea_link: i64,
    idea_document: i64,
    docs: Vec<i64>,
    doc_link: i64,
    last_event: i64,
    agent_patch: i64,
    agent_delete: i64,
    agent_off: i64,
    agent_on: i64,
    template_delete: i64,
    key_rotate: i64,
    key_revoke: i64,
    /// A paired worker, for the revoke sample.
    worker_revoke: i64,
    /// Another worker's key, and two runs it claimed (run id and lease id):
    /// one to report started, one to report finished.
    worker_key: String,
    remote_started: (i64, String),
    remote_finish: (i64, String),
    agent_runs: i64,
    /// An active run with no process behind it, for the cancel sample.
    run_cancel: i64,
    /// A queued run held back because its issue touches the same code as the
    /// cancel sample's, for the override sample.
    run_held: i64,
    /// A queued run waiting for a time, for the start-now sample.
    run_waiting: i64,
    /// Contexts of `agent_runs`: edit, reset (holding a session) and archive,
    /// for the REST samples, then the same three for the MCP cases.
    contexts: Vec<i64>,
    project_context: i64,
    /// A project context with instructions waiting for approval.
    waiting_area: i64,
    /// Extensions for the update, enable (starts disabled), disable, rotate
    /// and delete samples.
    ext: Vec<i64>,
    /// Automation rules of TRK: update, enable (starts off), disable, delete.
    rules: Vec<i64>,
    /// Webhooks of TRK: update, enable (starts off), disable, delete, rotate
    /// the secret, and one that holds a finished delivery for redelivery.
    hooks: Vec<i64>,
    hook_delivery: i64,
    /// The plan version of the workflow `flow-plan`.
    plan_version: String,
    /// The repository of project INT, whose task 1 has a change to integrate
    /// (integration allowed).
    _int_repo: tempfile::TempDir,
    /// A run of project CPY with a kept working copy, and its repository.
    kept_run: i64,
    _copy_repo: tempfile::TempDir,
    /// The review of task REV-1's change (opened by the first review case),
    /// and two people to ask.
    review: i64,
    reviewers: [i64; 2],
    /// The review of task REV-2's change, opened while building, and the
    /// first comment of a thread on it.
    commented_review: i64,
    review_thread: i64,
    /// A base of the agent team `based` in TRK, waiting: approved by one
    /// sample and dropped by the next.
    team_base: i64,
    /// A base build of INT that is still going.
    held_build: i64,
    remote_build: (String, i64, String),
}

/// The model agent (no model call runs in these tests) and a proposed card.
async fn coordinator_world(s: &Server) -> (i64, i64) {
    let made = s
        .ok(
            "POST",
            "/api/v1/agents",
            Some(
                json!({"name": "mind", "command": "claude", "model": "small",
                        "on_assign": false, "projects": ["TRK"]}),
            ),
        )
        .await;
    let agent = made["id"]
        .as_i64()
        .or(made["agent"]["id"].as_i64())
        .unwrap();
    let kind: i64 = s
        .store
        .read(|c| {
            Ok(c.query_row(
                "SELECT t.id FROM issue_type t JOIN project p ON p.id = t.project_id
                 WHERE p.key = 'TRK' ORDER BY t.id LIMIT 1",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    let card = s
        .ok(
            "POST",
            "/api/v1/projects/TRK/issues",
            Some(json!({"title": "Proposed by the coordinator", "type_id": kind})),
        )
        .await["number"]
        .as_i64()
        .unwrap();
    s.store
        .write(move |tx| {
            tx.execute(
                "INSERT INTO coordinator_call (project_id, kind, question, state, created)
                 SELECT id, 'question', 'q', 'done', 1 FROM project WHERE key = 'TRK'",
                [],
            )?;
            let call = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO coordinator_proposal (issue_id, call_id, state, created)
                 SELECT i.id, ?1, 'waiting', 1 FROM issue i JOIN project p ON p.id = i.project_id
                 WHERE p.key = 'TRK' AND i.number = ?2",
                [call, card],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    (agent, card)
}

/// An agent team of TRK with one built base waiting for approval.
async fn waiting_base(s: &Server) -> i64 {
    s.ok(
        "POST",
        "/api/v1/teams",
        Some(json!({"sort": "agent", "name": "based", "command": "claude", "projects": ["TRK"]})),
    )
    .await;
    s.store
        .write(|tx| {
            let owner = Principal {
                user_id: 1,
                role: Role::Owner,
                scope: Scope::Write,
            };
            let team = Named::Name("based".into());
            let new = NewBase {
                session_ref: "base-session".into(),
                map: "map".into(),
                commit: None,
                standing_mark: "mark".into(),
                tokens: 1,
                computer: "desk".into(),
                worker_id: None,
                folder: "/work/trk".into(),
                engine: team_base::engine(tx, "TRK", &team)?,
            };
            let bases = team_base::store(tx, 1, &owner, "TRK", &team, new)?;
            Ok(bases.waiting.map_or(0, |base| base.id))
        })
        .await
        .unwrap()
}

/// Project REV with task 1, whose change has one revision (no repository:
/// reviews never ask the provider), and two members.
async fn review_world(s: &Server) -> (i64, [i64; 2], i64, i64) {
    s.ok(
        "POST",
        "/api/v1/projects",
        Some(json!({"key": "REV", "name": "Review"})),
    )
    .await;
    s.ok(
        "POST",
        "/api/v1/projects/REV/issue-types",
        Some(json!({"name": "Task"})),
    )
    .await;
    for title in ["Review me", "Comment on me", "Allow me"] {
        s.ok(
            "POST",
            "/api/v1/projects/REV/issues",
            Some(json!({"title": title})),
        )
        .await;
    }
    let work = "1111111111111111111111111111111111111111".to_string();
    let repo = std::env::temp_dir().join("aurora-idempotency-review-repo");
    common::change::seed(&s.store, 1, "REV", 1, "rev-bot", &repo, work.clone()).await;
    common::change::seed(&s.store, 1, "REV", 2, "rev-bot-two", &repo, work.clone()).await;
    common::change::seed(&s.store, 1, "REV", 3, "rev-bot-three", &repo, work).await;
    // REV-3's run changed a file outside its limit.
    s.store
        .write(|tx| {
            Ok(tx.execute(
                "UPDATE run SET write_limit = '{\"paths\":[\"docs\"],\"shared\":[]}',
                        outside_paths = '[\"x\"]'
                 WHERE id = (SELECT MAX(id) FROM run)",
                [],
            )?)
        })
        .await
        .unwrap();
    let (commented_review, review_thread) = s
        .store
        .write(|tx| {
            let owner = Principal {
                user_id: 1,
                role: Role::Owner,
                scope: Scope::Write,
            };
            let review = aurora_store::reviews::open(tx, 1, &owner, "REV", 2, None)?;
            let thread = aurora_store::review_comments::add(
                tx,
                1,
                &owner,
                "REV",
                2,
                review.id,
                aurora_store::review_comments::NewReviewComment {
                    body: "a thread".into(),
                    ..Default::default()
                },
            )?;
            Ok((review.id, thread.comment.id))
        })
        .await
        .unwrap();
    let reviewers = s
        .store
        .write(|tx| {
            let mut ids = [0; 2];
            for (i, name) in ["reviewer one", "reviewer two"].into_iter().enumerate() {
                tx.execute(
                    "INSERT INTO user (name, kind, role) VALUES (?1, 'human', 'member')",
                    [name],
                )?;
                ids[i] = tx.last_insert_rowid();
            }
            Ok(ids)
        })
        .await
        .unwrap();
    // The open-review case, listed before the reviewer and decision cases,
    // makes the database's second review (REV-2's is the first).
    (
        commented_review + 1,
        reviewers,
        commented_review,
        review_thread,
    )
}

/// Project INT with task 1, whose change has one revision in a real
/// repository, and "allow integration" on.
async fn integration_world(s: &Server) -> tempfile::TempDir {
    s.ok(
        "POST",
        "/api/v1/projects",
        Some(json!({"key": "INT", "name": "Integration"})),
    )
    .await;
    s.ok(
        "POST",
        "/api/v1/projects/INT/issue-types",
        Some(json!({"name": "Task"})),
    )
    .await;
    s.ok(
        "POST",
        "/api/v1/projects/INT/issues",
        Some(json!({"title": "Integrate me"})),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let (repo, work) =
        common::change::repository(&dir.path().join("repo"), "aurora/INT-1-run1", false);
    common::change::seed(&s.store, 1, "INT", 1, "int-bot", &repo, work).await;
    s.ok(
        "PUT",
        "/api/v1/projects/INT/integration",
        Some(json!({"allowed": true})),
    )
    .await;
    s.ok(
        "PUT",
        "/api/v1/projects/INT/review-requirement",
        Some(json!({"required": false})),
    )
    .await;
    dir
}

/// Two teams of INT, which has a repository, running the fake agent: `builder`
/// for the sample that starts a build, and `holder` with a build going, for the
/// sample that cancels one. Returns that build's id.
async fn base_build_world(s: &Server) -> i64 {
    let bin = std::path::PathBuf::from(common::harness::BIN);
    let fake = bin
        .parent()
        .expect("a folder")
        .join("examples")
        .join(format!("fake_agent{}", std::env::consts::EXE_SUFFIX));
    for (name, args) in [("builder", json!([])), ("holder", json!(["--sleep", "60"]))] {
        s.ok(
            "POST",
            "/api/v1/teams",
            Some(
                json!({"sort": "agent", "name": name, "command": fake.display().to_string(),
                        "args": args, "projects": ["INT"]}),
            ),
        )
        .await;
    }
    let build = s
        .ok("POST", "/api/v1/projects/INT/teams/holder/base/build", None)
        .await["id"]
        .as_i64()
        .unwrap();
    for _ in 0..400 {
        let started: bool = s
            .store
            .read(move |c| {
                Ok(c.query_row(
                    "SELECT pid IS NOT NULL FROM team_base_build WHERE id = ?1",
                    [build],
                    |r| r.get(0),
                )?)
            })
            .await
            .unwrap();
        if started {
            return build;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("the build never started");
}

/// A team placed on a worker, and a worker that claimed a build of its base,
/// in project RMB. Returns the worker's key, the build's id and its lease.
async fn remote_build_world(s: &Server) -> (String, i64, String) {
    s.ok(
        "POST",
        "/api/v1/projects",
        Some(json!({"key": "RMB", "name": "Remote base"})),
    )
    .await;
    s.ok(
        "POST",
        "/api/v1/teams",
        Some(
            json!({"sort": "agent", "name": "remote-builder", "command": "claude",
                    "projects": ["RMB"]}),
        ),
    )
    .await;
    let agent: i64 = s
        .store
        .read(|c| {
            Ok(c.query_row(
                "SELECT id FROM user WHERE name = 'remote-builder'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    let code = s.ok("POST", "/api/v1/workers/pairing-codes", None).await;
    let paired = s
        .send(
            "",
            "POST",
            "/api/v1/worker/pair",
            Some(&json!({"code": code["code"], "name": "BASE-PC"})),
            None,
        )
        .await;
    assert_eq!(paired.status, 201, "{}", paired.body);
    let worker = paired.json()["worker"]["id"].as_i64().unwrap();
    let key = paired.json()["key"].as_str().unwrap().to_string();
    s.store
        .write(move |tx| {
            let owner = Principal {
                user_id: 1,
                role: Role::Owner,
                scope: Scope::Write,
            };
            tx.execute(
                "UPDATE agent SET placement = 'worker', tool = 'claude' WHERE user_id = ?1",
                [agent],
            )?;
            let mut settings = aurora_store::workers::settings(tx, worker)?.settings;
            settings.lease_secs = aurora_store::workers::MAX_LEASE_SECS;
            settings
                .clone_urls
                .insert("RMB".into(), "https://example.invalid/rmb.git".into());
            aurora_store::workers::update_settings(
                tx,
                aurora_store::now_millis(),
                &owner,
                worker,
                None,
                &settings,
            )
            .map(drop)
        })
        .await
        .unwrap();
    s.ok(
        "POST",
        "/api/v1/projects/RMB/teams/remote-builder/base/build",
        None,
    )
    .await;
    let tools = json!([{"name": "claude", "version": "1.0", "path": "claude",
                        "status": "ok", "signed_in": "unknown"}]);
    let answer = s
        .send(
            &key,
            "POST",
            "/api/v1/worker/poll",
            Some(&json!({"runs": [], "tools": tools, "builds_bases": true})),
            None,
        )
        .await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let build = answer.json()["build"].clone();
    let lease = build["lease_id"].as_str().unwrap().to_string();
    (key, build["build_id"].as_i64().unwrap(), lease)
}

/// Project CPY with a finished run whose working copy is still in the data
/// folder, holding nothing of its own, for the removal sample.
async fn kept_copy_world(s: &Server) -> (tempfile::TempDir, i64) {
    s.ok(
        "POST",
        "/api/v1/projects",
        Some(json!({"key": "CPY", "name": "Copies"})),
    )
    .await;
    s.ok(
        "POST",
        "/api/v1/projects/CPY/issue-types",
        Some(json!({"name": "Task"})),
    )
    .await;
    s.ok(
        "POST",
        "/api/v1/projects/CPY/issues",
        Some(json!({"title": "Keep me"})),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let (repo, work) =
        common::change::repository(&dir.path().join("repo"), "aurora/CPY-1-seed", false);
    common::change::seed(&s.store, 1, "CPY", 1, "copy-bot", &repo, work).await;
    let (run, branch): (i64, String) = s
        .store
        .read(|c| {
            Ok(c.query_row(
                "SELECT id, branch FROM run ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .await
        .unwrap();
    let path = s._dir.path().join("worktrees").join(run.to_string());
    let path = path.display().to_string();
    common::change::git(
        &repo,
        &["worktree", "add", "-q", "-b", &branch, &path, "main"],
    );
    let repo = repo.display().to_string();
    s.store
        .write(move |tx| {
            Ok(tx.execute(
                "UPDATE run SET worktree_state = 'kept', worktree_repo = ?2,
                                worktree_path = ?3, base_ref = 'main'
                 WHERE id = ?1",
                aurora_store::rusqlite::params![run, repo, path],
            )?)
        })
        .await
        .unwrap();
    (dir, run)
}

async fn build_world(s: &Server) -> World {
    let project = s
        .ok(
            "POST",
            "/api/v1/projects",
            Some(json!({"key": "TRK", "name": "Tracker"})),
        )
        .await;
    let cols: Vec<i64> = project["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(id)
        .collect();
    let task = id(&s
        .ok(
            "POST",
            "/api/v1/projects/TRK/issue-types",
            Some(json!({"name": "Task"})),
        )
        .await);
    let mut spare = Vec::new();
    for name in ["Spare one", "Spare two"] {
        let made = s
            .ok(
                "POST",
                "/api/v1/projects/TRK/issue-types",
                Some(json!({"name": name})),
            )
            .await;
        spare.push(id(&made));
    }
    let mut labels = Vec::new();
    for name in ["alpha", "beta"] {
        let made = s
            .ok(
                "POST",
                "/api/v1/projects/TRK/labels",
                Some(json!({"name": name})),
            )
            .await;
        labels.push(id(&made));
    }
    for n in 1..=10 {
        s.ok(
            "POST",
            "/api/v1/projects/TRK/issues",
            Some(json!({"title": format!("Issue {n}"), "type_id": task})),
        )
        .await;
    }
    s.ok("POST", "/api/v1/projects/TRK/issues/4/archive", None)
        .await;
    let link = s
        .ok(
            "POST",
            "/api/v1/projects/TRK/issues/7/links",
            Some(json!({"kind": "blocks", "to": 8})),
        )
        .await;
    let mut comments = Vec::new();
    for body in ["one", "two"] {
        let made = s
            .ok(
                "POST",
                "/api/v1/projects/TRK/issues/9/comments",
                Some(json!({"body": body})),
            )
            .await;
        comments.push(id(&made));
    }
    let mut inits = Vec::new();
    for name in ["Patch me", "Delete me"] {
        let made = s
            .ok(
                "POST",
                "/api/v1/projects/TRK/initiatives",
                Some(json!({"name": name})),
            )
            .await;
        inits.push(id(&made));
    }
    // A sketch with requirements 1 and 2 and the initiative link 1.
    let made = s
        .ok(
            "POST",
            "/api/v1/projects/TRK/initiatives",
            Some(json!({"name": "Sketched", "status": "proposed"})),
        )
        .await;
    let init_sketch = id(&made);
    for text in ["first", "second"] {
        s.ok(
            "POST",
            &format!("/api/v1/projects/TRK/initiatives/{init_sketch}/requirements"),
            Some(json!({"text": text, "kind": "must"})),
        )
        .await;
    }
    s.ok(
        "POST",
        &format!("/api/v1/projects/TRK/initiatives/{init_sketch}/links"),
        Some(json!({"kind": "depends_on", "to": inits[0]})),
    )
    .await;
    let mut docs = Vec::new();
    for n in 1..=7 {
        let made = s
            .ok(
                "POST",
                "/api/v1/projects/TRK/documents",
                Some(json!({"title": format!("Doc {n}"), "body": "v1"})),
            )
            .await;
        docs.push(id(&made));
    }
    s.ok(
        "PATCH",
        &format!("/api/v1/projects/TRK/documents/{}", docs[4]),
        Some(json!({"body": "v2"})),
    )
    .await;
    s.ok(
        "POST",
        &format!("/api/v1/projects/TRK/documents/{}/archive", docs[3]),
        None,
    )
    .await;
    let doc_link = s
        .ok(
            "POST",
            &format!("/api/v1/projects/TRK/documents/{}/links", docs[6]),
            Some(json!({"issue": 1})),
        )
        .await;
    for name in ["reader", "gone"] {
        s.ok(
            "PUT",
            &format!("/api/v1/consumers/{name}"),
            Some(json!({"start": "beginning"})),
        )
        .await;
    }
    let events = s.ok("GET", "/api/v1/events?limit=500", None).await;
    let last_event = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(id)
        .max()
        .unwrap();

    s.ok(
        "POST",
        "/api/v1/projects",
        Some(json!({"key": "COL", "name": "Columns"})),
    )
    .await;
    let temp = s
        .ok(
            "POST",
            "/api/v1/projects/COL/columns",
            Some(json!({"name": "Temp", "state_type": "backlog"})),
        )
        .await;
    let columns = s.ok("GET", "/api/v1/projects/COL/columns", None).await;
    let col_order: Vec<i64> = columns.as_array().unwrap().iter().map(id).collect();

    let mut agents = Vec::new();
    for (name, enabled) in [
        ("bot-patch", true),
        ("bot-delete", true),
        ("bot-off", false),
        ("bot-on", true),
    ] {
        let made = s
            .ok(
                "POST",
                "/api/v1/agents",
                Some(json!({"name": name, "command": "echo", "enabled": enabled})),
            )
            .await;
        agents.push(id(&made));
    }
    let template = s
        .ok(
            "PUT",
            &format!("/api/v1/agents/{}/templates", agents[0]),
            Some(json!({"project": "TRK", "body": "Work on {{issue.key}}"})),
        )
        .await;
    let mut keys = Vec::new();
    for name in ["rotate me", "revoke me"] {
        let made = s
            .ok("POST", "/api/v1/keys", Some(json!({"name": name})))
            .await;
        keys.push(id(&made));
    }
    // Triggers are off so that no sample starts a run by accident.
    let runs_agent = s
        .ok(
            "POST",
            "/api/v1/agents",
            Some(
                json!({"name": "bot-runs", "command": "echo", "projects": ["TRK"],
                        "on_assign": false, "on_mention": false}),
            ),
        )
        .await;
    let agent_runs = id(&runs_agent);
    let chat = id(&s
        .ok(
            "POST",
            "/api/v1/projects/TRK/issues/8/chats",
            Some(json!({"agent": agent_runs})),
        )
        .await);
    let boot = s.runner.boot_id().to_string();
    let run_cancel = s
        .store
        .write(move |tx| {
            let made = aurora_store::runs::create_run(
                tx,
                aurora_store::now_millis(),
                None,
                aurora_store::runs::NewRun {
                    agent_id: agent_runs,
                    project: "TRK".into(),
                    number: 10,
                    reason: aurora_store::runs::RunReason::Manual,
                    trigger_event_id: None,
                    message: Some("held".into()),
                    template_source: None,
                    template_id: None,
                    edited: false,
                    boot_id: boot,
                    failed: None,
                    worktree_root: None,
                    base_branch: None,
                    comment_id: None,
                    limits: None,
                },
            )?;
            Ok(made.run.id)
        })
        .await
        .unwrap();
    // Issue 8 touches the same code as issue 10, whose run is going, so its
    // run waits in the queue (a hold) for the override sample.
    let boot = s.runner.boot_id().to_string();
    let run_held = s
        .store
        .write(move |tx| {
            let owner = aurora_store::auth::Principal {
                user_id: 1,
                role: aurora_store::auth::Role::Owner,
                scope: aurora_store::auth::Scope::Write,
            };
            for number in [8, 10] {
                aurora_store::areas::set_areas(
                    tx,
                    aurora_store::now_millis(),
                    &owner,
                    "TRK",
                    number,
                    &["held-area".to_string()],
                )?;
            }
            let made = aurora_store::runs::create_run(
                tx,
                aurora_store::now_millis(),
                None,
                aurora_store::runs::NewRun {
                    agent_id: agent_runs,
                    project: "TRK".into(),
                    number: 8,
                    reason: aurora_store::runs::RunReason::Manual,
                    trigger_event_id: None,
                    message: Some("held".into()),
                    template_source: None,
                    template_id: None,
                    edited: false,
                    boot_id: boot,
                    failed: None,
                    worktree_root: None,
                    base_branch: None,
                    comment_id: None,
                    limits: Some(aurora_store::runs::Limits::default()),
                },
            )?;
            assert_eq!(made.run.status, aurora_store::runs::RunStatus::Queued);
            Ok(made.run.id)
        })
        .await
        .unwrap();
    // A queued run waiting for a time (a usage-limit restart), for the
    // start-now sample.
    let boot = s.runner.boot_id().to_string();
    let run_waiting = s
        .store
        .write(move |tx| {
            let made = aurora_store::runs::create_run(
                tx,
                aurora_store::now_millis(),
                None,
                aurora_store::runs::NewRun {
                    agent_id: agent_runs,
                    project: "TRK".into(),
                    number: 7,
                    reason: aurora_store::runs::RunReason::Manual,
                    trigger_event_id: None,
                    message: Some("waiting".into()),
                    template_source: None,
                    template_id: None,
                    edited: false,
                    boot_id: boot,
                    failed: None,
                    worktree_root: None,
                    base_branch: None,
                    comment_id: None,
                    // No room at all, as for a usage-limit restart: it waits.
                    limits: Some(aurora_store::runs::Limits {
                        max_runs: 0,
                        max_queued_per_agent: i64::MAX,
                        max_queue_wait_ms: 0,
                    }),
                },
            )?;
            tx.execute(
                "UPDATE run SET not_before = 4102444800000 WHERE id = ?1",
                [made.run.id],
            )?;
            Ok(made.run.id)
        })
        .await
        .unwrap();
    let mut contexts = Vec::new();
    for n in 0..8 {
        let made = s
            .ok(
                "POST",
                &format!("/api/v1/agents/{agent_runs}/contexts"),
                Some(json!({"name": format!("context {n}")})),
            )
            .await;
        contexts.push(id(&made));
    }
    let project_context = id(&s
        .ok(
            "POST",
            "/api/v1/projects/TRK/contexts",
            Some(json!({"name": "Fixture project context"})),
        )
        .await);
    // An area whose team wrote instructions nobody approved yet.
    let waiting_area = id(&s
        .ok(
            "POST",
            "/api/v1/projects/TRK/contexts",
            Some(json!({"name": "Waiting area"})),
        )
        .await);
    s.store
        .write(move |tx| {
            tx.execute(
                "INSERT INTO project_context_version (context_id, version, instructions, created)
                 VALUES (?1, 1, 'Proposed', 1)",
                [waiting_area],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let mut ext = Vec::new();
    for n in 0..5 {
        let made = s
            .ok(
                "POST",
                "/api/v1/extensions",
                Some(json!({
                    "name": format!("ext-{n}"), "version": "1.0.0", "api_version": 1,
                    "permissions": ["events.read"],
                })),
            )
            .await;
        ext.push(id(&made));
    }
    s.ok(
        "POST",
        &format!("/api/v1/extensions/{}/disable", ext[1]),
        None,
    )
    .await;
    // Rules that never match, for the automation samples (rule 1 starts off).
    let mut rules = Vec::new();
    for n in 0..4 {
        let made = s
            .ok(
                "POST",
                "/api/v1/projects/TRK/automations",
                Some(json!({
                    "name": format!("rule-{n}"),
                    "trigger": {"event": "issue.archived"},
                    "condition": {"field": "title", "op": "eq", "value": "never"},
                    "actions": [{"kind": "comment", "text": "x"}],
                })),
            )
            .await;
        rules.push(id(&made));
    }
    s.ok(
        "POST",
        &format!("/api/v1/projects/TRK/automations/{}/disable", rules[1]),
        None,
    )
    .await;
    // Workflows for the samples: flow-2 starts on, the others off.
    for n in 0..4 {
        s.ok(
            "POST",
            "/api/v1/projects/TRK/workflows",
            Some(json!({"definition": workflow(&format!("flow-{n}"), "")})),
        )
        .await;
    }
    s.ok("POST", "/api/v1/projects/TRK/workflows/flow-2/enable", None)
        .await;
    // A plan of its own, so no other sample changes its version.
    let plan_label = id(&s
        .ok(
            "POST",
            "/api/v1/projects/TRK/labels",
            Some(json!({"name": "planned", "color": "#000000"})),
        )
        .await);
    let plan_document = id(&s
        .ok(
            "POST",
            "/api/v1/projects/TRK/documents",
            Some(json!({"title": "Plan"})),
        )
        .await);
    let mut planned = workflow("flow-plan", "");
    planned["plan_label"] = json!(plan_label);
    planned["plan_document"] = json!(plan_document);
    s.ok(
        "POST",
        "/api/v1/projects/TRK/workflows",
        Some(json!({"definition": planned})),
    )
    .await;
    let read = s
        .ok("GET", "/api/v1/projects/TRK/workflows/flow-plan", None)
        .await;
    let plan_version = read["plan"]["version"].as_str().unwrap().to_string();
    let mut hooks = Vec::new();
    for n in 0..6 {
        let made = s
            .ok(
                "POST",
                "/api/v1/projects/TRK/webhooks",
                Some(json!({
                    "name": format!("hook-{n}"),
                    "url": "https://hooks.example.com/a",
                    "kinds": ["issue.*"],
                    "enabled": n != 1,
                })),
            )
            .await;
        hooks.push(id(&made));
    }
    for name in ["put-me", "delete-me"] {
        s.ok(
            "POST",
            "/api/v1/dashboards",
            Some(dashboard(name, "Before")),
        )
        .await;
    }
    let pinged = s
        .ok(
            "POST",
            &format!("/api/v1/projects/TRK/webhooks/{}/ping", hooks[5]),
            None,
        )
        .await;
    let hook_delivery = id(&pinged);
    // Only a finished delivery can be sent again.
    s.store
        .write(move |tx| {
            Ok(tx.execute(
                "UPDATE webhook_delivery SET state = 'failed', finished = 1 WHERE id = ?1",
                [hook_delivery],
            )?)
        })
        .await
        .unwrap();
    let with_session = vec![contexts[1], contexts[4]];
    let agent_written = contexts[6];
    s.store
        .write(move |tx| {
            for context in &with_session {
                tx.execute(
                    "UPDATE agent_context SET session_ref = 'saved-session' WHERE id = ?1",
                    [context],
                )?;
            }
            // Instructions an agent wrote and nobody approved yet.
            tx.execute(
                "UPDATE agent_context
                 SET instructions = 'written by the agent', instructions_version = 2,
                     instructions_by = (SELECT user_id FROM agent WHERE id = ?1)
                 WHERE id = ?2",
                [agent_runs, agent_written],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    // Issues 6 and 10 wait for a person, for the confirm and send-back samples.
    s.store
        .write(|tx| {
            Ok(tx.execute(
                "INSERT INTO issue_confirmation (issue_id, state, note, changed)
                 SELECT id, 'ready', 'look at the header', 1 FROM issue WHERE number IN (6, 10)",
                [],
            )?)
        })
        .await
        .unwrap();
    // An unread notification of the caller, for the mark-as-read sample.
    s.store
        .write(move |tx| {
            Ok(tx.execute(
                "INSERT INTO notification (id, user_id, run_id, kind, created)
                 VALUES (1, 1, ?1, 'needs_person', 1)",
                [run_held],
            )?)
        })
        .await
        .unwrap();
    // Two workflow links waiting for a person, for the confirm and reject
    // samples.
    s.store
        .write(|tx| {
            Ok(tx.execute(
                "INSERT INTO workflow_firing (id, workflow_id, workflow_name, workflow_version,
                     link_key, project_id, issue_id, first_event_id, latest_event_id, created,
                     due, column_id, body_json, state)
                 SELECT f.id, 1, 'build', 1, 'again', i.project_id, i.id, 1, 1, 1, 1, i.column_id,
                        '{\"link\":{\"key\":\"again\",\"on\":\"issue.created\",\
                          \"action\":{\"kind\":\"delegate\"}},\"node\":null}',
                        'waiting'
                 FROM issue i JOIN project p ON p.id = i.project_id
                 JOIN (SELECT 901 AS id UNION ALL SELECT 902) f
                 WHERE p.key = 'TRK' AND i.number = 1",
                [],
            )?)
        })
        .await
        .unwrap();
    // A limit stop with its marker, for the dismiss sample. It belongs to no
    // listed workflow: the samples that edit one would take the marker down.
    s.store
        .write(|tx| {
            Ok(tx.execute(
                "INSERT INTO workflow_firing (id, workflow_id, workflow_name, workflow_version,
                     link_key, project_id, issue_id, first_event_id, latest_event_id, created,
                     due, column_id, body_json, state, marker)
                 SELECT 903, 999, workflow_name, workflow_version, link_key, project_id,
                        issue_id, first_event_id, latest_event_id, created, due, column_id,
                        body_json, 'stopped_limit', 'open'
                 FROM workflow_firing WHERE id = 901",
                [],
            )?)
        })
        .await
        .unwrap();
    // A project of its own, so that the gate holds back no other sample.
    s.ok(
        "POST",
        "/api/v1/projects",
        Some(json!({"key": "TRG", "name": "Triage"})),
    )
    .await;
    s.ok(
        "PATCH",
        "/api/v1/projects/TRG/intake",
        Some(json!({"enabled": true, "review_removals": true})),
    )
    .await;
    s.ok(
        "POST",
        "/api/v1/projects/TRG/issue-types",
        Some(json!({"name": "Task"})),
    )
    .await;
    for title in ["Waiting", "Waiting too"] {
        s.ok(
            "POST",
            "/api/v1/projects/TRG/issues",
            Some(json!({"title": title})),
        )
        .await;
    }
    // Ideas 1 and 2 with requirement 1, for the idea samples and cases.
    for title in ["Idea", "Other idea"] {
        s.ok(
            "POST",
            "/api/v1/projects/TRK/ideas",
            Some(json!({"title": title})),
        )
        .await;
    }
    let idea_requirement = id(&s
        .ok(
            "POST",
            "/api/v1/projects/TRK/ideas/1/requirements",
            Some(json!({"text": "It works", "kind": "must"})),
        )
        .await);
    // Requirements and links of ideas share their ids with the initiatives'.
    let idea_link = id(&s
        .ok(
            "POST",
            "/api/v1/projects/TRK/ideas/1/links",
            Some(json!({"kind": "conflicts_with", "to": 2})),
        )
        .await);
    let attached = s
        .ok(
            "POST",
            "/api/v1/projects/TRK/ideas/1/documents",
            Some(json!({"document_id": docs[2]})),
        )
        .await;
    let idea_document = attached["documents"][0]["link_id"]
        .as_i64()
        .expect("a link id");
    let proposals = [
        planned_idea(s, "Planned").await,
        planned_idea(s, "Planned too").await,
    ];
    // A dropped idea with an open card.
    let (dropped, proposal) = planned_idea(s, "Dropped").await;
    let path = format!("/api/v1/projects/TRK/ideas/{dropped}");
    s.ok(
        "POST",
        &format!("{path}/proposal/accept"),
        Some(json!({"proposal_id": proposal})),
    )
    .await;
    s.ok(
        "POST",
        &format!("{path}/stage"),
        Some(json!({"stage": "dropped"})),
    )
    .await;
    let unplanned = [
        approved_idea(s, "To ask about").await,
        approved_idea(s, "To break down").await,
    ];
    let waiting = waiting_idea(s).await;
    let delivered = delivered_idea(s, "Delivered").await;
    let by_initiative = by_initiative(s, waiting).await;
    let code = s.ok("POST", "/api/v1/workers/pairing-codes", None).await;
    let paired = s
        .send(
            "",
            "POST",
            "/api/v1/worker/pair",
            Some(&json!({"code": code["code"], "name": "SAMPLE-PC"})),
            None,
        )
        .await;
    assert_eq!(paired.status, 201, "{}", paired.body);
    let worker_revoke = paired.json()["worker"]["id"].as_i64().unwrap();
    let (worker_key, remote_started, remote_finish) = remote_world(s).await;
    let int_repo = integration_world(s).await;
    let (review, reviewers, commented_review, review_thread) = review_world(s).await;
    let (copy_repo, kept_run) = kept_copy_world(s).await;
    let cycle = s
        .ok(
            "POST",
            "/api/v1/projects/TRK/cycles",
            Some(json!({"name": "Sample"})),
        )
        .await["id"]
        .as_i64()
        .unwrap();
    let card_cycle = s
        .ok(
            "POST",
            "/api/v1/projects/TRK/cycles",
            Some(json!({"name": "For cards"})),
        )
        .await["id"]
        .as_i64()
        .unwrap();
    let team_base = waiting_base(s).await;
    let held_build = base_build_world(s).await;
    let remote_build = remote_build_world(s).await;
    let (model_agent, proposed) = coordinator_world(s).await;
    World {
        model_agent,
        proposed,
        team_base,
        held_build,
        remote_build,
        cycle,
        card_cycle,
        _copy_repo: copy_repo,
        kept_run,
        _int_repo: int_repo,
        review,
        reviewers,
        commented_review,
        review_thread,
        worker_revoke,
        worker_key,
        remote_started,
        remote_finish,
        waiting,
        by_initiative,
        delivered,
        dropped,
        proposals,
        unplanned,
        agent_runs,
        chat,
        run_cancel,
        run_held,
        run_waiting,
        contexts,
        project_context,
        waiting_area,
        rules,
        hooks,
        hook_delivery,
        plan_version,
        ext,
        cols,
        col_order,
        col_temp: id(&temp),
        task,
        spare1: spare[0],
        spare2: spare[1],
        label_a: labels[0],
        label_b: labels[1],
        link: id(&link),
        comment_edit: comments[0],
        comment_delete: comments[1],
        init_patch: inits[0],
        init_delete: inits[1],
        init_sketch,
        idea_requirement,
        idea_link,
        idea_document,
        docs,
        doc_link: id(&doc_link),
        last_event,
        agent_patch: agents[0],
        agent_delete: agents[1],
        agent_off: agents[2],
        agent_on: agents[3],
        template_delete: id(&template),
        key_rotate: keys[0],
        key_revoke: keys[1],
    }
}

struct Sample {
    method: &'static str,
    template: &'static str,
    path: String,
    body: Option<Value>,
    /// Another valid body, for the "same id, different request" check.
    alt: Option<Value>,
    status: u16,
    /// The response carries a one-time key.
    secret: bool,
    /// Sent with this key instead of the owner's (a worker's).
    bearer: Option<String>,
}

fn dashboard(name: &str, title: &str) -> Value {
    json!({
        "name": name,
        "title": title,
        "widgets": [{"title": "All", "type": "count", "source": "issues"}],
    })
}

/// A valid workflow of the agent `bot-runs`.
fn workflow(name: &str, description: &str) -> Value {
    json!({
        "name": name,
        "description": description,
        "budget": {"max_runs_per_day": 5},
        "nodes": [{"key": "build", "role": "Builder", "agent": "bot-runs"}],
        "links": [{"key": "start", "on": "issue.created",
                   "action": {"kind": "start_node"}, "to": "build"}],
    })
}

fn template(name: &str) -> Value {
    let mut body = workflow(name, "");
    if let Some(map) = body.as_object_mut() {
        map.remove("name");
        map.remove("description");
    }
    if let Some(node) = body["nodes"][0].as_object_mut() {
        node.remove("agent");
    }
    json!({"format": "aurora.workflow-template", "format_version": 1,
           "name": name, "version": 1, "workflow": body})
}

async fn initiative_of(s: &Server, project: &'static str, number: i64) -> i64 {
    s.store
        .read(move |c| {
            Ok(c.query_row(
                "SELECT r.initiative_id FROM idea_record r JOIN project p ON p.id = r.project_id
                 WHERE p.key = ?1 AND r.number = ?2",
                aurora_store::rusqlite::params![project, number],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap()
}

/// What the samples that plan by initiative work on; each entry starts with an
/// initiative id.
struct ByInitiative {
    /// Approved ideas nothing was proposed for, as [`approved_idea`] answers.
    unplanned: [(i64, i64, i64); 2],
    /// Planned ideas, as [`planned_idea`] answers.
    proposals: [(i64, i64); 2],
    waiting: i64,
}

async fn by_initiative(s: &Server, waiting: i64) -> ByInitiative {
    let mut unplanned = [
        approved_idea(s, "To ask by initiative").await,
        approved_idea(s, "To break down by initiative").await,
    ];
    let mut proposals = [
        planned_idea(s, "Planned by initiative").await,
        planned_idea(s, "Planned by initiative too").await,
    ];
    for idea in &mut unplanned {
        idea.0 = initiative_of(s, "TRK", idea.0).await;
    }
    for idea in &mut proposals {
        idea.0 = initiative_of(s, "TRK", idea.0).await;
    }
    ByInitiative {
        unplanned,
        proposals,
        waiting: initiative_of(s, "TPL", waiting).await,
    }
}

/// An approved idea of TRK with one must requirement: its number, the
/// requirement's id and its version.
async fn approved_idea(s: &Server, title: &str) -> (i64, i64, i64) {
    let made = s
        .ok(
            "POST",
            "/api/v1/projects/TRK/ideas",
            Some(json!({"title": title})),
        )
        .await;
    let number = made["number"].as_i64().unwrap();
    let path = format!("/api/v1/projects/TRK/ideas/{number}");
    let must = s
        .ok(
            "POST",
            &format!("{path}/requirements"),
            Some(json!({"text": "It works", "kind": "must"})),
        )
        .await;
    let approved = s
        .ok(
            "POST",
            &format!("{path}/stage"),
            Some(json!({"stage": "approved"})),
        )
        .await;
    (
        number,
        must["id"].as_i64().unwrap(),
        approved["version"].as_i64().unwrap(),
    )
}

/// A project of its own with a planner workflow, so no other idea is planned,
/// and an approved idea waiting for it. The planner link settles for a day:
/// no run starts while the samples run, so nothing changes behind a dump.
async fn waiting_idea(s: &Server) -> i64 {
    s.ok(
        "POST",
        "/api/v1/projects",
        Some(json!({"key": "TPL", "name": "Planned"})),
    )
    .await;
    s.ok(
        "POST",
        "/api/v1/agents",
        Some(
            json!({"name": "bot-plan", "command": "echo", "projects": ["TPL"],
                    "on_assign": false, "on_mention": false}),
        ),
    )
    .await;
    s.ok(
        "POST",
        "/api/v1/projects/TPL/workflows",
        Some(json!({"definition": {
            "name": "plan",
            "budget": {"max_runs_per_day": 5},
            "nodes": [{"key": "plan", "role": "Planner", "agent": "bot-plan",
                       "rights": ["read", "plan_ideas"]}],
            "links": [{"key": "approved", "on": "idea.approved", "settle_seconds": 86_400,
                       "action": {"kind": "start_node"}, "to": "plan"}],
        }})),
    )
    .await;
    s.ok("POST", "/api/v1/projects/TPL/workflows/plan/enable", None)
        .await;
    let made = s
        .ok(
            "POST",
            "/api/v1/projects/TPL/ideas",
            Some(json!({"title": "Waits"})),
        )
        .await;
    let number = made["number"].as_i64().unwrap();
    let path = format!("/api/v1/projects/TPL/ideas/{number}");
    s.ok(
        "POST",
        &format!("{path}/requirements"),
        Some(json!({"text": "It works", "kind": "must"})),
    )
    .await;
    s.ok(
        "POST",
        &format!("{path}/stage"),
        Some(json!({"stage": "approved"})),
    )
    .await;
    number
}

fn tasks(title: &str, requirement: i64) -> Value {
    json!({
        "tasks": [{
            "key": "a", "title": title, "goal": "g", "done_when": "d", "size": "small",
            "team": "owner"
        }],
        "coverage": [{"requirement_id": requirement, "tasks": ["a"]}]
    })
}

/// The body of a proposal for an idea [`approved_idea`] made.
fn proposal_of(version: i64, requirement: i64, title: &str) -> Value {
    let mut body = tasks(title, requirement);
    body["version"] = json!(version);
    body
}

fn discovery_of(version: i64, existing: &str) -> Value {
    json!({"version": version, "existing": existing, "feasibility": "Feasible",
           "risks": ["None known"], "size": "small"})
}

/// An approved idea with a proposal that passed. Returns the idea's number and
/// the proposal's id.
async fn planned_idea(s: &Server, title: &str) -> (i64, i64) {
    let (number, requirement, _) = approved_idea(s, title).await;
    let breakdown: Breakdown =
        serde_json::from_value(tasks(&format!("Task of {title}"), requirement)).unwrap();
    let proposal = s
        .store
        .write(move |tx| {
            let actor = Principal {
                user_id: 1,
                role: Role::Owner,
                scope: Scope::Write,
            };
            let version = ideas::get_idea(tx, "TRK", number)?.idea.version;
            idea_planning::propose(tx, 1, &actor, "TRK", number, version, breakdown)
        })
        .await
        .unwrap();
    assert!(proposal.problems.is_empty(), "{:?}", proposal.problems);
    (number, proposal.id)
}

/// An accepted idea whose only card is finished, with a proposed evaluation.
/// Returns the idea's number and the evaluation's id.
async fn delivered_idea(s: &Server, title: &str) -> (i64, i64) {
    let (number, proposal) = planned_idea(s, title).await;
    s.ok(
        "POST",
        &format!("/api/v1/projects/TRK/ideas/{number}/proposal/accept"),
        Some(json!({"proposal_id": proposal})),
    )
    .await;
    let evaluation = s
        .store
        .write(move |tx| {
            let actor = Principal {
                user_id: 1,
                role: Role::Owner,
                scope: Scope::Write,
            };
            let card = ideas::get_idea(tx, "TRK", number)?.tracing.coverage[0].tasks[0].number;
            let column_id = projects::list_columns(tx, "TRK")?
                .into_iter()
                .find(|c| c.state_type == StateType::Completed)
                .expect("a completed column")
                .id;
            let target = MoveTarget {
                column_id,
                before: None,
                after: None,
                position: None,
                skip_reason: None,
            };
            issues::move_issue(tx, 2, &actor, "TRK", card, target)?;
            let idea = ideas::get_idea(tx, "TRK", number)?.idea;
            // Stored as an agent's proposal is, which only a workflow run can make.
            tx.execute(
                "INSERT INTO idea_evaluation (idea_id, idea_version, note, outcomes_json,
                     author_kind, created, created_by)
                 VALUES (?1, ?2, 'Delivered as planned', '[]', 'assistant', 3, 1)",
                [idea.id, idea.version],
            )?;
            Ok(tx.last_insert_rowid())
        })
        .await
        .unwrap();
    (number, evaluation)
}

fn evaluation_of(note: &str) -> Value {
    json!({"note": note, "outcomes": []})
}

fn sample(method: &'static str, template: &'static str, path: &str, status: u16) -> Sample {
    Sample {
        method,
        template,
        path: format!("/api/v1{path}"),
        body: None,
        alt: None,
        status,
        secret: false,
        bearer: None,
    }
}

/// An agent placed on a worker, a worker that may run two at once, and two
/// runs it claimed, in project RMT (so TRK's numbers stay as the other tests
/// expect).
async fn remote_world(s: &Server) -> (String, (i64, String), (i64, String)) {
    s.ok(
        "POST",
        "/api/v1/projects",
        Some(json!({"key": "RMT", "name": "Remote"})),
    )
    .await;
    s.ok(
        "POST",
        "/api/v1/projects/RMT/issue-types",
        Some(json!({"name": "Task"})),
    )
    .await;
    let agent = s
        .ok(
            "POST",
            "/api/v1/agents",
            Some(
                json!({"name": "remote-sample", "command": "claude", "placement": "worker",
                        "tool": "claude", "projects": ["RMT"], "max_concurrent": 2}),
            ),
        )
        .await;
    let code = s.ok("POST", "/api/v1/workers/pairing-codes", None).await;
    let paired = s
        .send(
            "",
            "POST",
            "/api/v1/worker/pair",
            Some(&json!({"code": code["code"], "name": "REMOTE-PC"})),
            None,
        )
        .await;
    assert_eq!(paired.status, 201, "{}", paired.body);
    let worker = paired.json()["worker"]["id"].as_i64().unwrap();
    let key = paired.json()["key"].as_str().unwrap().to_string();
    s.store
        .write(move |tx| {
            let owner = Principal {
                user_id: 1,
                role: Role::Owner,
                scope: Scope::Write,
            };
            let mut settings = aurora_store::workers::settings(tx, worker)?.settings;
            settings.max_runs = 2;
            // Nothing renews the claims below. With the usual lease the server
            // ends those runs by itself while a slow test is still comparing
            // dumps.
            settings.lease_secs = aurora_store::workers::MAX_LEASE_SECS;
            aurora_store::workers::update_settings(
                tx,
                aurora_store::now_millis(),
                &owner,
                worker,
                None,
                &settings,
            )
            .map(drop)
        })
        .await
        .unwrap();
    let tools = json!([{"name": "claude", "version": "1.0", "path": "claude",
                        "status": "ok", "signed_in": "unknown"}]);
    let mut claimed = Vec::new();
    for title in ["Remote one", "Remote two"] {
        let issue = s
            .ok(
                "POST",
                "/api/v1/projects/RMT/issues",
                Some(json!({"title": title})),
            )
            .await;
        s.ok(
            "POST",
            &format!("/api/v1/agents/{}/runs", id(&agent)),
            Some(json!({"issue": format!("RMT-{}", issue["number"])})),
        )
        .await;
        let answer = s
            .send(
                &key,
                "POST",
                "/api/v1/worker/poll",
                Some(&json!({"runs": [], "tools": tools})),
                None,
            )
            .await;
        assert_eq!(answer.status, 200, "{}", answer.body);
        let offer = answer.json()["offer"].clone();
        claimed.push((
            offer["run_id"].as_i64().unwrap(),
            offer["lease_id"].as_str().unwrap().to_string(),
        ));
    }
    let finish = claimed.pop().unwrap();
    let started = claimed.pop().unwrap();
    (key, started, finish)
}

impl Sample {
    fn by_worker(mut self, key: &str) -> Sample {
        self.bearer = Some(key.to_string());
        self
    }

    fn body(mut self, body: Value, alt: Value) -> Sample {
        self.body = Some(body);
        self.alt = Some(alt);
        self
    }

    fn secret(mut self) -> Sample {
        self.secret = true;
        self
    }
}

/// One valid request per mutating endpoint that takes a request id.
fn samples(w: &World) -> Vec<Sample> {
    let p = "/projects/TRK";
    let d = |n: usize| w.docs[n];
    let mut reversed = w.col_order.clone();
    reversed.reverse();
    let mut rotated = w.col_order.clone();
    rotated.rotate_left(1);
    vec![
        sample("POST", "/keys", "/keys", 201)
            .body(json!({"name": "new key"}), json!({"name": "other new key"}))
            .secret(),
        // Not in TRK: the idea column it makes would change what the column
        // samples see.
        sample(
            "POST",
            "/projects/{key}/idea-cards",
            "/projects/RMT/idea-cards",
            201,
        )
        .body(json!({"title": "An idea"}), json!({"title": "Another idea"})),
        sample(
            "DELETE",
            "/keys/{id}",
            &format!("/keys/{}", w.key_revoke),
            204,
        ),
        sample(
            "POST",
            "/keys/{id}/rotate",
            &format!("/keys/{}/rotate", w.key_rotate),
            200,
        )
        .secret(),
        sample(
            "POST",
            "/workers/pairing-codes",
            "/workers/pairing-codes",
            201,
        )
        .secret(),
        sample(
            "POST",
            "/workers/{id}/revoke",
            &format!("/workers/{}/revoke", w.worker_revoke),
            204,
        ),
        sample("POST", "/worker/poll", "/worker/poll", 200)
            .body(
                json!({"runs": [{"run_id": w.remote_started.0, "lease_id": w.remote_started.1}]}),
                json!({"runs": []}),
            )
            .by_worker(&w.worker_key),
        sample(
            "POST",
            "/worker/runs/{id}/started",
            &format!("/worker/runs/{}/started", w.remote_started.0),
            200,
        )
        .body(
            json!({"lease_id": w.remote_started.1, "pid": 4242}),
            json!({"lease_id": w.remote_started.1, "pid": 4343}),
        )
        .by_worker(&w.worker_key),
        // After the started sample: only a running run takes output.
        sample(
            "POST",
            "/worker/runs/{id}/output",
            &format!("/worker/runs/{}/output", w.remote_started.0),
            200,
        )
        .body(
            json!({"lease_id": w.remote_started.1, "offset": 0, "stream": "o",
                   "data": "hello\n"}),
            json!({"lease_id": w.remote_started.1, "offset": 0, "stream": "o",
                   "data": "other\n"}),
        )
        .by_worker(&w.worker_key),
        sample(
            "POST",
            "/worker/runs/{id}/finish",
            &format!("/worker/runs/{}/finish", w.remote_finish.0),
            200,
        )
        .body(
            json!({"lease_id": w.remote_finish.1, "end": "exited", "exit_code": 0}),
            json!({"lease_id": w.remote_finish.1, "end": "exited", "exit_code": 1}),
        )
        .by_worker(&w.worker_key),
        sample(
            "POST",
            "/worker/builds/{id}/started",
            &format!("/worker/builds/{}/started", w.remote_build.1),
            200,
        )
        .body(
            json!({"lease_id": w.remote_build.2, "commit": "a".repeat(40), "folder": "/base"}),
            json!({"lease_id": w.remote_build.2, "commit": "b".repeat(40), "folder": "/base"}),
        )
        .by_worker(&w.remote_build.0),
        sample(
            "POST",
            "/worker/builds/{id}/output",
            &format!("/worker/builds/{}/output", w.remote_build.1),
            200,
        )
        .body(
            json!({"lease_id": w.remote_build.2, "offset": 0, "stream": "o",
                   "data": "hello\n"}),
            json!({"lease_id": w.remote_build.2, "offset": 0, "stream": "o",
                   "data": "other\n"}),
        )
        .by_worker(&w.remote_build.0),
        sample(
            "POST",
            "/worker/builds/{id}/finish",
            &format!("/worker/builds/{}/finish", w.remote_build.1),
            200,
        )
        .body(
            json!({"lease_id": w.remote_build.2, "end": "exited", "exit_code": 0}),
            json!({"lease_id": w.remote_build.2, "end": "exited", "exit_code": 1}),
        )
        .by_worker(&w.remote_build.0),
        sample("POST", "/extensions", "/extensions", 201)
            .body(
                json!({"name": "ext-new", "version": "1.0.0", "api_version": 1, "permissions": []}),
                json!({"name": "ext-other", "version": "1.0.0", "api_version": 1, "permissions": []}),
            )
            .secret(),
        sample(
            "PUT",
            "/extensions/{id}",
            &format!("/extensions/{}", w.ext[0]),
            200,
        )
        .body(
            json!({"name": "ext-0", "version": "2.0.0", "api_version": 1, "permissions": ["events.read"]}),
            json!({"name": "ext-0", "version": "3.0.0", "api_version": 1, "permissions": ["events.read"]}),
        ),
        sample(
            "POST",
            "/extensions/{id}/enable",
            &format!("/extensions/{}/enable", w.ext[1]),
            200,
        ),
        sample(
            "POST",
            "/extensions/{id}/disable",
            &format!("/extensions/{}/disable", w.ext[2]),
            200,
        ),
        sample(
            "POST",
            "/extensions/{id}/rotate-key",
            &format!("/extensions/{}/rotate-key", w.ext[3]),
            200,
        )
        .secret(),
        sample(
            "DELETE",
            "/extensions/{id}",
            &format!("/extensions/{}", w.ext[4]),
            204,
        ),
        sample(
            "POST",
            "/projects/{key}/automations",
            "/projects/TRK/automations",
            201,
        )
        .body(
            json!({"name": "rule-new", "trigger": {"event": "issue.created"},
                   "actions": [{"kind": "comment", "text": "hi"}]}),
            json!({"name": "rule-other", "trigger": {"event": "issue.created"},
                   "actions": [{"kind": "comment", "text": "hello"}]}),
        ),
        sample(
            "PATCH",
            "/projects/{key}/automations/{id}",
            &format!("/projects/TRK/automations/{}", w.rules[0]),
            200,
        )
        .body(json!({"name": "renamed"}), json!({"name": "renamed again"})),
        sample(
            "POST",
            "/projects/{key}/automations/{id}/enable",
            &format!("/projects/TRK/automations/{}/enable", w.rules[1]),
            200,
        ),
        sample(
            "POST",
            "/projects/{key}/automations/{id}/disable",
            &format!("/projects/TRK/automations/{}/disable", w.rules[2]),
            200,
        ),
        sample(
            "DELETE",
            "/projects/{key}/automations/{id}",
            &format!("/projects/TRK/automations/{}", w.rules[3]),
            204,
        ),
        sample(
            "POST",
            "/projects/{key}/workflows",
            "/projects/TRK/workflows",
            201,
        )
        .body(
            json!({"definition": workflow("flow-new", "")}),
            json!({"definition": workflow("flow-newer", "")}),
        ),
        sample(
            "POST",
            "/projects/{key}/workflow-templates/import",
            "/projects/TRK/workflow-templates/import",
            201,
        )
        .body(
            json!({"template": template("taken-in"), "roles": {"Builder": "bot-runs"}}),
            json!({"template": template("taken-in-other"), "roles": {"Builder": "bot-runs"}}),
        ),
        sample(
            "PUT",
            "/projects/{key}/workflows/{name}",
            "/projects/TRK/workflows/flow-0",
            200,
        )
        .body(
            json!({"version": 1, "definition": workflow("flow-0", "edited")}),
            json!({"version": 1, "definition": workflow("flow-0", "edited again")}),
        ),
        sample(
            "POST",
            "/projects/{key}/workflows/{name}/enable",
            "/projects/TRK/workflows/flow-1/enable",
            200,
        ),
        sample(
            "POST",
            "/projects/{key}/workflows/{name}/disable",
            "/projects/TRK/workflows/flow-2/disable",
            200,
        ),
        sample(
            "DELETE",
            "/projects/{key}/workflows/{name}",
            "/projects/TRK/workflows/flow-3",
            204,
        ),
        sample(
            "POST",
            "/projects/{key}/workflows/{name}/pause",
            "/projects/TRK/workflows/flow-1/pause",
            200,
        )
        .body(json!({"reason": "wait"}), json!({"reason": "wait longer"})),
        sample(
            "POST",
            "/projects/{key}/workflows/{name}/resume",
            "/projects/TRK/workflows/flow-1/resume",
            200,
        ),
        sample(
            "POST",
            "/projects/{key}/workflows/{name}/plan/accept",
            "/projects/TRK/workflows/flow-plan/plan/accept",
            200,
        )
        .body(
            json!({"version": w.plan_version}),
            json!({"version": "another"}),
        ),
        sample("POST", "/dashboards", "/dashboards", 201).body(
            dashboard("new-dash", "New"),
            dashboard("other-dash", "Other"),
        ),
        sample("PUT", "/dashboards/{name}", "/dashboards/put-me", 200).body(
            dashboard("put-me", "After"),
            dashboard("put-me", "After again"),
        ),
        sample("DELETE", "/dashboards/{name}", "/dashboards/delete-me", 204),
        sample("POST", "/projects/{key}/webhooks", "/projects/TRK/webhooks", 201)
            .body(
                json!({"name": "new hook", "url": "https://hooks.example.com/b", "kinds": ["issue.*"]}),
                json!({"name": "other hook", "url": "https://hooks.example.com/c", "kinds": ["issue.*"]}),
            )
            .secret(),
        sample(
            "PATCH",
            "/projects/{key}/webhooks/{id}",
            &format!("/projects/TRK/webhooks/{}", w.hooks[0]),
            200,
        )
        .body(json!({"name": "renamed"}), json!({"name": "renamed again"})),
        sample(
            "POST",
            "/projects/{key}/webhooks/{id}/enable",
            &format!("/projects/TRK/webhooks/{}/enable", w.hooks[1]),
            200,
        ),
        sample(
            "POST",
            "/projects/{key}/webhooks/{id}/disable",
            &format!("/projects/TRK/webhooks/{}/disable", w.hooks[2]),
            200,
        ),
        sample(
            "DELETE",
            "/projects/{key}/webhooks/{id}",
            &format!("/projects/TRK/webhooks/{}", w.hooks[3]),
            204,
        ),
        sample(
            "POST",
            "/projects/{key}/webhooks/{id}/rotate-secret",
            &format!("/projects/TRK/webhooks/{}/rotate-secret", w.hooks[4]),
            200,
        )
        .secret(),
        sample(
            "POST",
            "/projects/{key}/webhooks/{id}/ping",
            &format!("/projects/TRK/webhooks/{}/ping", w.hooks[0]),
            202,
        ),
        sample(
            "POST",
            "/projects/{key}/webhooks/{id}/deliveries/{delivery}/redeliver",
            &format!(
                "/projects/TRK/webhooks/{}/deliveries/{}/redeliver",
                w.hooks[5], w.hook_delivery
            ),
            202,
        ),
        sample("POST", "/users", "/users", 201)
            .body(json!({"name": "user-new"}), json!({"name": "user-other"})),
        sample("POST", "/teams", "/teams", 201).body(
            json!({"sort": "human", "name": "team-new"}),
            json!({"sort": "human", "name": "team-other"}),
        ),
        sample("PATCH", "/teams/{team}", "/teams/team-new", 200)
            .body(json!({"description": "one"}), json!({"description": "two"})),
        sample(
            "POST",
            "/projects/{key}/teams/{team}/base/build",
            "/projects/INT/teams/builder/base/build",
            202,
        ),
        sample(
            "POST",
            "/projects/{key}/teams/{team}/base/build/{id}/cancel",
            &format!("/projects/INT/teams/holder/base/build/{}/cancel", w.held_build),
            200,
        ),
        sample(
            "POST",
            "/projects/{key}/teams/{team}/base/approve",
            "/projects/TRK/teams/based/base/approve",
            200,
        )
        .body(json!({"id": w.team_base}), json!({"id": 0})),
        sample(
            "DELETE",
            "/projects/{key}/teams/{team}/base/{id}",
            &format!("/projects/TRK/teams/based/base/{}", w.team_base),
            200,
        ),
        sample("POST", "/agents", "/agents", 201).body(
            json!({"name": "bot-new", "command": "echo"}),
            json!({"name": "bot-other", "command": "echo"}),
        ),
        sample("POST", "/agents", "/agents", 201)
            .body(
                json!({"name": "bot-key", "command": "echo", "create_key": true}),
                json!({"name": "bot-key-other", "command": "echo", "create_key": true}),
            )
            .secret(),
        sample(
            "PATCH",
            "/agents/{id}",
            &format!("/agents/{}", w.agent_patch),
            200,
        )
        .body(json!({"description": "d"}), json!({"description": "e"})),
        sample(
            "DELETE",
            "/agents/{id}",
            &format!("/agents/{}", w.agent_delete),
            204,
        ),
        sample(
            "POST",
            "/agents/{id}/enable",
            &format!("/agents/{}/enable", w.agent_off),
            200,
        ),
        sample(
            "POST",
            "/agents/{id}/disable",
            &format!("/agents/{}/disable", w.agent_on),
            200,
        ),
        sample(
            "PUT",
            "/agents/{id}/templates",
            &format!("/agents/{}/templates", w.agent_patch),
            201,
        )
        .body(
            json!({"project": "TRK", "issue_type_id": w.task, "body": "Typed {{issue.title}}"}),
            json!({"project": "TRK", "issue_type_id": w.task, "body": "Typed again"}),
        ),
        sample(
            "DELETE",
            "/agents/{id}/templates/{template_id}",
            &format!("/agents/{}/templates/{}", w.agent_patch, w.template_delete),
            204,
        ),
        sample(
            "POST",
            "/agents/{id}/runs",
            &format!("/agents/{}/runs", w.agent_runs),
            201,
        )
        .body(json!({"issue": "TRK-6"}), json!({"issue": "TRK-7"})),
        sample(
            "PUT",
            "/agents/{id}/chat-rules",
            &format!("/agents/{}/chat-rules", w.agent_patch),
            204,
        )
        .body(json!({"rules": "Ask first."}), json!({"rules": "Other rules."})),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/chats",
            "/projects/TRK/issues/9/chats",
            201,
        )
        .body(json!({"agent": w.agent_runs}), json!({"agent": w.agent_patch})),
        sample(
            "POST",
            "/chats/{id}/messages",
            &format!("/chats/{}/messages", w.chat),
            201,
        )
        .body(json!({"body": "hello"}), json!({"body": "other words"})),
        sample(
            "POST",
            "/agents/{id}/contexts",
            &format!("/agents/{}/contexts", w.agent_runs),
            201,
        )
        .body(json!({"name": "fresh"}), json!({"name": "fresh two"})),
        sample("POST", "/projects/{key}/contexts", "/projects/TRK/contexts", 201)
            .body(json!({"name": "UI"}), json!({"name": "Rendering"})),
        sample("POST", "/projects/{key}/contexts/import", "/projects/TRK/contexts/import", 201)
            .body(json!({"source_id": w.contexts[0], "name": "Imported"}),
                  json!({"source_id": w.contexts[0], "name": "Different import"})),
        sample("PUT", "/projects/{key}/contexts/{id}",
            &format!("/projects/TRK/contexts/{}", w.project_context), 200)
            .body(json!({"name": "Edited context", "instructions": "revised"}),
                  json!({"name": "Another edited context", "instructions": "other"})),
        sample("POST", "/projects/{key}/contexts/{id}/approve",
            &format!("/projects/TRK/contexts/{}/approve", w.waiting_area), 200)
            .body(json!({"version": 1}), json!({"version": 2})),
        sample("PUT", "/projects/{key}/contexts/{id}/agents/{agent}",
            &format!("/projects/TRK/contexts/{}/agents/{}", w.project_context, w.agent_runs), 200)
            .body(json!({"unlink": false}), json!({"unlink": true})),
        sample(
            "PUT",
            "/agents/{id}/context-rules",
            &format!("/agents/{}/context-rules", w.agent_runs),
            200,
        )
        .body(
            json!({"rules": [{"kind": "label", "value": "ui", "context": "UI"}]}),
            json!({"rules": [{"kind": "issue_type", "value": "Task", "context": "Core"}]}),
        ),
        sample(
            "PATCH",
            "/contexts/{id}",
            &format!("/contexts/{}", w.contexts[0]),
            200,
        )
        .body(
            json!({"instructions": "new text"}),
            json!({"instructions": "other text"}),
        ),
        sample(
            "POST",
            "/contexts/{id}/reset",
            &format!("/contexts/{}/reset", w.contexts[1]),
            200,
        ),
        sample(
            "POST",
            "/contexts/{id}/approve-instructions",
            &format!("/contexts/{}/approve-instructions", w.contexts[6]),
            200,
        )
        .body(json!({"version": 2}), json!({"version": 3})),
        sample(
            "POST",
            "/contexts/{id}/archive",
            &format!("/contexts/{}/archive", w.contexts[2]),
            200,
        ),
        sample(
            "DELETE",
            "/contexts/{id}",
            &format!("/contexts/{}", w.contexts[7]),
            204,
        ),
        sample(
            "POST",
            "/runs/{id}/override-hold",
            &format!("/runs/{}/override-hold", w.run_held),
            200,
        ),
        sample(
            "POST",
            "/runs/{id}/start-now",
            &format!("/runs/{}/start-now", w.run_waiting),
            200,
        ),
        sample(
            "POST",
            "/admin/housekeeping/copies/{run}/remove",
            &format!("/admin/housekeeping/copies/{}/remove", w.kept_run),
            200,
        ),
        sample("POST", "/notifications/read", "/notifications/read", 200)
            .body(json!({"up_to": 1}), json!({"up_to": 2})),
        sample(
            "POST",
            "/projects/{key}/workflows/firings/{id}/confirm",
            &format!("{p}/workflows/firings/901/confirm"),
            200,
        ),
        sample(
            "POST",
            "/projects/{key}/workflows/firings/{id}/reject",
            &format!("{p}/workflows/firings/902/reject"),
            200,
        ),
        sample(
            "POST",
            "/projects/{key}/workflows/firings/{id}/dismiss",
            &format!("{p}/workflows/firings/903/dismiss"),
            200,
        ),
        sample(
            "POST",
            "/runs/{id}/cancel",
            &format!("/runs/{}/cancel", w.run_cancel),
            200,
        ),
        sample(
            "PUT",
            "/projects/{key}/issues/{number}/areas",
            &format!("{p}/issues/9/areas"),
            200,
        )
        .body(
            json!({"areas": ["docs", "@store"]}),
            json!({"areas": ["crates"]}),
        ),
        sample(
            "POST",
            "/projects/{key}/cycles",
            &format!("{p}/cycles"),
            201,
        )
        .body(json!({"name": "New cycle"}), json!({"name": "Other cycle"})),
        sample(
            "PATCH",
            "/projects/{key}/cycles/{id}",
            &format!("{p}/cycles/{}", w.cycle),
            200,
        )
        .body(json!({"objective": "Ship"}), json!({"objective": "Wait"})),
        sample(
            "POST",
            "/projects/{key}/cycles/{id}/state",
            &format!("{p}/cycles/{}/state", w.cycle),
            200,
        )
        .body(json!({"state": "open"}), json!({"state": "closed"})),
        sample(
            "PUT",
            "/projects/{key}/issues/{number}/cycle",
            &format!("{p}/issues/9/cycle"),
            200,
        )
        .body(json!({"cycle_id": w.card_cycle}), json!({"cycle_id": null})),
        sample("PUT", "/projects/{key}/notes", &format!("{p}/notes"), 200).body(
            json!({"document_id": d(0)}),
            json!({"document_id": d(1)}),
        ),
        sample("DELETE", "/projects/{key}/notes", &format!("{p}/notes"), 200),
        sample("POST", "/projects", "/projects", 201).body(
            json!({"key": "NEW", "name": "New"}),
            json!({"key": "NEW2", "name": "New"}),
        ),
        sample("PATCH", "/projects/{key}", p, 200)
            .body(json!({"name": "Renamed"}), json!({"name": "Renamed again"})),
        sample(
            "PATCH",
            "/projects/{key}/completion-policy",
            "/projects/TRK/completion-policy",
            200,
        )
        .body(
            json!({"require_blockers_done": true}),
            json!({"check_timeout_seconds": 90}),
        ),
        sample(
            "POST",
            "/projects/{key}/test-definitions",
            &format!("{p}/test-definitions"),
            201,
        )
        .body(
            json!({"name": "unit", "command": ["cargo", "test"]}),
            json!({"name": "lint", "command": ["cargo", "clippy"]}),
        ),
        // The definition the sample before made: the first of the world.
        sample(
            "PATCH",
            "/projects/{key}/test-definitions/{id}",
            &format!("{p}/test-definitions/1"),
            200,
        )
        .body(
            json!({"cost_class": "cheap"}),
            json!({"cost_class": "expensive"}),
        ),
        sample(
            "DELETE",
            "/projects/{key}/test-definitions/{id}",
            &format!("{p}/test-definitions/1"),
            200,
        ),
        // Project REV has a repository set and change revisions: 2 is REV-1's,
        // after the integration world's. Its definition is the second made.
        sample(
            "POST",
            "/projects/{key}/test-definitions",
            "/projects/REV/test-definitions",
            201,
        )
        .body(
            json!({"name": "unit", "command": ["cargo", "test"]}),
            json!({"name": "lint", "command": ["cargo", "clippy"]}),
        ),
        sample(
            "POST",
            "/projects/{key}/validation-runs",
            "/projects/REV/validation-runs",
            201,
        )
        .body(
            json!({"definition_id": 2, "revision_id": 2}),
            json!({"definition_id": 2, "revision_id": 3}),
        ),
        // What the run by hand below starts, and what the override below skips.
        sample(
            "POST",
            "/projects/{key}/workflows",
            "/projects/REV/workflows",
            201,
        )
        .body(
            json!({"definition": {"name": "tests", "links": [
                {"key": "r", "on": "validation.requested",
                 "action": {"kind": "require_tests", "definitions": ["unit"]}},
                {"key": "c", "on": "issue.completed",
                 "action": {"kind": "require_tests", "definitions": ["unit"]}}]}}),
            json!({"definition": {"name": "other", "links": [
                {"key": "r", "on": "validation.requested",
                 "action": {"kind": "require_tests", "definitions": ["lint"]}}]}}),
        ),
        sample(
            "POST",
            "/projects/{key}/workflows/{name}/enable",
            "/projects/REV/workflows/tests/enable",
            200,
        ),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/validation-runs",
            "/projects/REV/issues/1/validation-runs",
            201,
        ),
        sample(
            "PATCH",
            "/projects/{key}/intake",
            "/projects/TRK/intake",
            200,
        )
        .body(json!({"route_agents": true}), json!({"route_people": false})),
        sample(
            "PUT",
            "/projects/{key}/integration",
            "/projects/TRK/integration",
            200,
        )
        .body(json!({"allowed": true}), json!({"allowed": false})),
        sample(
            "PUT",
            "/projects/{key}/review-requirement",
            "/projects/TRK/review-requirement",
            200,
        )
        .body(json!({"required": false}), json!({"required": true})),
        sample(
            "PUT",
            "/projects/{key}/cycle-requirement",
            "/projects/TRK/cycle-requirement",
            200,
        )
        .body(json!({"required": true}), json!({"required": false})),
        sample(
            "PUT",
            "/projects/{key}/coordinator",
            "/projects/TRK/coordinator",
            200,
        )
        .body(
            json!({"state": "on", "model_agent_id": w.model_agent}),
            json!({"state": "paused"}),
        ),
        sample(
            "POST",
            "/projects/{key}/coordinator/calls",
            "/projects/TRK/coordinator/calls",
            201,
        )
        .body(json!({"question": "Why?"}), json!({"question": "Who?"})),
        sample(
            "PUT",
            "/projects/{key}/coordinator/proposals/{number}",
            &format!("/projects/TRK/coordinator/proposals/{}", w.proposed),
            200,
        )
        .body(json!({"accepted": true}), json!({"accepted": false})),
        sample(
            "PUT",
            "/projects/{key}/agent-approvals",
            "/projects/TRK/agent-approvals",
            200,
        )
        .body(json!({"counts": true}), json!({"counts": false})),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/change/integrate",
            "/projects/INT/issues/1/change/integrate",
            200,
        ),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/change/reviews",
            "/projects/REV/issues/1/change/reviews",
            200,
        )
        .body(
            json!({}),
            json!({"revision": "1111111111111111111111111111111111111111"}),
        ),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/change/review-override",
            "/projects/REV/issues/1/change/review-override",
            200,
        )
        .body(json!({"reason": "urgent"}), json!({"reason": "later"})),
        // REV has a task_completion rule by now, so its revision is pending.
        sample(
            "PUT",
            "/projects/{key}/validation-requirement",
            "/projects/REV/validation-requirement",
            200,
        )
        .body(json!({"required": true}), json!({"required": false})),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/change/validation-override",
            "/projects/REV/issues/1/change/validation-override",
            200,
        )
        .body(json!({"reason": "urgent"}), json!({"reason": "later"})),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/change/paths-override",
            "/projects/REV/issues/3/change/paths-override",
            200,
        )
        .body(json!({"reason": "urgent"}), json!({"reason": "later"})),
        sample(
            "PUT",
            "/projects/{key}/shared-paths",
            "/projects/REV/shared-paths",
            200,
        )
        .body(json!({"paths": ["docs"]}), json!({"paths": ["scripts"]})),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/change/reviews/{review}/reviewers",
            &format!("/projects/REV/issues/1/change/reviews/{}/reviewers", w.review),
            200,
        )
        .body(
            json!({"user_id": w.reviewers[0]}),
            json!({"user_id": w.reviewers[1]}),
        ),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/change/reviews/{review}/decisions",
            &format!("/projects/REV/issues/1/change/reviews/{}/decisions", w.review),
            200,
        )
        .body(
            json!({"decision": "approve"}),
            json!({"decision": "request_changes"}),
        ),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/change/reviews/{review}/comments",
            &format!(
                "/projects/REV/issues/2/change/reviews/{}/comments",
                w.commented_review
            ),
            201,
        )
        .body(
            json!({"body": "on a line", "path": "a.rs", "side": "new", "line": 1}),
            json!({"body": "a reply", "parent": w.review_thread}),
        ),
        sample(
            "PATCH",
            "/projects/{key}/issues/{number}/change/reviews/{review}/comments/{comment}",
            &format!(
                "/projects/REV/issues/2/change/reviews/{}/comments/{}",
                w.commented_review, w.review_thread
            ),
            200,
        )
        .body(json!({"body": "edited"}), json!({"body": "edited again"})),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/change/reviews/{review}/comments/{comment}/resolve",
            &format!(
                "/projects/REV/issues/2/change/reviews/{}/comments/{}/resolve",
                w.commented_review, w.review_thread
            ),
            200,
        ),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/change/reviews/{review}/comments/{comment}/reopen",
            &format!(
                "/projects/REV/issues/2/change/reviews/{}/comments/{}/reopen",
                w.commented_review, w.review_thread
            ),
            200,
        ),
        sample(
            "PATCH",
            "/projects/{key}/issues/{number}/readiness",
            "/projects/TRK/issues/1/readiness",
            200,
        )
        .body(
            json!({"standalone_reason": "alone"}),
            json!({"open_question": "which one?"}),
        ),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/triage",
            "/projects/TRG/issues/1/triage",
            200,
        )
        .body(
            json!({"outcome": "backlog", "reason": "later"}),
            json!({"outcome": "reject", "reason": "no"}),
        ),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/removal",
            "/projects/TRG/issues/2/removal",
            200,
        )
        .body(
            json!({"request": {"reason": "not needed"}}),
            json!({"request": {"reason": "twice"}}),
        ),
        sample(
            "PUT",
            "/projects/{key}/issues/{number}/confirmation",
            "/projects/TRK/issues/1/confirmation",
            200,
        )
        .body(json!({"required": true}), json!({"required": false})),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/confirmation/confirm",
            "/projects/TRK/issues/10/confirmation/confirm",
            200,
        )
        .body(json!({}), json!({"column_id": 1})),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/confirmation/send-back",
            "/projects/TRK/issues/6/confirmation/send-back",
            200,
        )
        .body(json!({"reason": "again"}), json!({"reason": "once more"})),
        // Before the column is added: the order must list every column.
        sample(
            "PUT",
            "/projects/{key}/columns/order",
            "/projects/COL/columns/order",
            200,
        )
        .body(json!({"ids": reversed}), json!({"ids": rotated})),
        sample(
            "POST",
            "/projects/{key}/columns",
            "/projects/COL/columns",
            201,
        )
        .body(
            json!({"name": "Review", "state_type": "started"}),
            json!({"name": "Review two", "state_type": "started"}),
        ),
        sample(
            "PATCH",
            "/projects/{key}/columns/{id}",
            &format!("/projects/COL/columns/{}", w.col_order[0]),
            200,
        )
        .body(json!({"name": "Renamed col"}), json!({"name": "Other col"})),
        sample(
            "DELETE",
            "/projects/{key}/columns/{id}",
            &format!("/projects/COL/columns/{}", w.col_temp),
            204,
        ),
        sample(
            "POST",
            "/projects/{key}/issue-types",
            &format!("{p}/issue-types"),
            201,
        )
        .body(json!({"name": "Bug"}), json!({"name": "Chore"})),
        sample(
            "PATCH",
            "/projects/{key}/issue-types/{id}",
            &format!("{p}/issue-types/{}", w.spare1),
            200,
        )
        .body(
            json!({"name": "Spare renamed"}),
            json!({"name": "Spare other"}),
        ),
        sample(
            "DELETE",
            "/projects/{key}/issue-types/{id}",
            &format!("{p}/issue-types/{}", w.spare2),
            204,
        ),
        sample(
            "POST",
            "/projects/{key}/labels",
            &format!("{p}/labels"),
            201,
        )
        .body(
            json!({"name": "new-label", "color": "#112233"}),
            json!({"name": "other-label"}),
        ),
        sample(
            "PATCH",
            "/projects/{key}/labels/{id}",
            &format!("{p}/labels/{}", w.label_a),
            200,
        )
        .body(json!({"name": "alpha two"}), json!({"color": "#445566"})),
        sample(
            "DELETE",
            "/projects/{key}/labels/{id}",
            &format!("{p}/labels/{}", w.label_b),
            204,
        ),
        sample(
            "POST",
            "/projects/{key}/issues",
            &format!("{p}/issues"),
            201,
        )
        .body(
            json!({"title": "A new issue", "type_id": w.task}),
            json!({"title": "Another issue", "type_id": w.task}),
        ),
        sample(
            "PATCH",
            "/projects/{key}/issues/{number}",
            &format!("{p}/issues/1"),
            200,
        )
        .body(
            json!({"title": "Changed"}),
            json!({"title": "Changed again"}),
        ),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/move",
            &format!("{p}/issues/2/move"),
            200,
        )
        .body(
            json!({"column_id": w.cols[1]}),
            json!({"column_id": w.cols[2]}),
        ),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/archive",
            &format!("{p}/issues/3/archive"),
            200,
        ),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/unarchive",
            &format!("{p}/issues/4/unarchive"),
            200,
        ),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/follow-ups",
            &format!("{p}/issues/7/follow-ups"),
            201,
        )
        .body(
            json!({"context_id": w.project_context, "title": "Elsewhere"}),
            json!({"context_id": w.project_context, "title": "Elsewhere, other"}),
        ),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/links",
            &format!("{p}/issues/5/links"),
            201,
        )
        .body(
            json!({"kind": "relates", "to": 6}),
            json!({"kind": "blocks", "to": 6}),
        ),
        sample(
            "DELETE",
            "/projects/{key}/links/{id}",
            &format!("{p}/links/{}", w.link),
            204,
        ),
        sample(
            "POST",
            "/projects/{key}/issues/{number}/comments",
            &format!("{p}/issues/9/comments"),
            201,
        )
        .body(json!({"body": "hello"}), json!({"body": "hello again"})),
        // The body of an upload is the file; the JSON of the sample is stored as one.
        sample(
            "POST",
            "/projects/{key}/issues/{number}/artifacts",
            &format!("{p}/issues/9/artifacts?name=report.json"),
            201,
        )
        .body(json!({"report": "one"}), json!({"report": "two"})),
        // The artifact the sample before made: the first of the world.
        sample(
            "POST",
            "/projects/{key}/artifacts/{id}/revisions",
            &format!("{p}/artifacts/1/revisions"),
            201,
        )
        .body(json!({"report": "three"}), json!({"report": "four"})),
        sample(
            "POST",
            "/projects/{key}/artifacts/{id}/revisions/{number}/review",
            &format!("{p}/artifacts/1/revisions/3/review"),
            200,
        )
        .body(json!({"decision": "approve"}), json!({"decision": "reject"})),
        sample(
            "POST",
            "/projects/{key}/artifacts/{id}/revisions/{number}/comments",
            &format!("{p}/artifacts/1/revisions/3/comments"),
            201,
        )
        .body(json!({"body": "cut off"}), json!({"body": "too dark"})),
        sample("PUT", "/settings/team-bases", "/settings/team-bases", 200)
            .body(json!({"far_commits": 5}), json!({"far_commits": 6})),
        sample("PUT", "/settings/threads", "/settings/threads", 200)
            .body(json!({"keep_days": 30}), json!({"keep_days": 60})),
        sample("PUT", "/settings/artifacts", "/settings/artifacts", 200).body(
            json!({"max_file_bytes": 5_000_000}),
            json!({"max_file_bytes": 6_000_000}),
        ),
        sample(
            "PUT",
            "/projects/{key}/artifacts/retention",
            &format!("{p}/artifacts/retention"),
            200,
        )
        // One revision kept, so that the pass below has a file to remove.
        .body(json!({"max_revisions": 1}), json!({"max_revisions": 6})),
        sample(
            "POST",
            "/projects/{key}/artifacts/retention/run",
            &format!("{p}/artifacts/retention/run"),
            200,
        ),
        sample(
            "PATCH",
            "/projects/{key}/comments/{id}",
            &format!("{p}/comments/{}", w.comment_edit),
            200,
        )
        .body(json!({"body": "edited"}), json!({"body": "edited again"})),
        sample(
            "DELETE",
            "/projects/{key}/comments/{id}",
            &format!("{p}/comments/{}", w.comment_delete),
            204,
        ),
        sample("POST", "/projects/{key}/ideas", &format!("{p}/ideas"), 201)
            .body(json!({"title": "Third"}), json!({"title": "Fourth"})),
        sample(
            "PATCH",
            "/projects/{key}/ideas/{number}",
            &format!("{p}/ideas/1"),
            200,
        )
        .body(json!({"title": "Retitled"}), json!({"title": "Other"})),
        sample(
            "POST",
            "/projects/{key}/ideas/{number}/stage",
            &format!("{p}/ideas/1/stage"),
            200,
        )
        .body(json!({"stage": "proposed"}), json!({"stage": "approved"})),
        sample(
            "POST",
            "/projects/{key}/ideas/{number}/requirements",
            &format!("{p}/ideas/1/requirements"),
            201,
        )
        .body(
            json!({"text": "Fast", "kind": "should"}),
            json!({"text": "Small", "kind": "should"}),
        ),
        sample(
            "PATCH",
            "/projects/{key}/ideas/{number}/requirements/{id}",
            &format!("{p}/ideas/1/requirements/{}", w.idea_requirement),
            200,
        )
        .body(
            json!({"status": "answered"}),
            json!({"status": "covered"}),
        ),
        sample(
            "DELETE",
            "/projects/{key}/ideas/{number}/requirements/{id}",
            &format!("{p}/ideas/1/requirements/{}", w.idea_requirement),
            204,
        ),
        sample(
            "POST",
            "/projects/{key}/ideas/{number}/links",
            &format!("{p}/ideas/1/links"),
            201,
        )
        .body(
            json!({"kind": "depends_on", "to": 2}),
            json!({"kind": "refines", "to": 2}),
        ),
        sample(
            "DELETE",
            "/projects/{key}/ideas/{number}/links/{id}",
            &format!("{p}/ideas/1/links/{}", w.idea_link),
            204,
        ),
        sample(
            "POST",
            "/projects/{key}/ideas/{number}/documents",
            &format!("{p}/ideas/1/documents"),
            201,
        )
        .body(
            json!({"document_id": w.docs[0]}),
            json!({"document_id": w.docs[1]}),
        ),
        sample(
            "DELETE",
            "/projects/{key}/ideas/{number}/documents/{id}",
            &format!("{p}/ideas/1/documents/{}", w.idea_document),
            204,
        ),
        sample(
            "POST",
            "/projects/{key}/ideas/{number}/open-tasks",
            &format!("{p}/ideas/{}/open-tasks", w.dropped),
            200,
        )
        .body(json!({"choice": "keep"}), json!({"choice": "park"})),
        sample(
            "POST",
            "/projects/{key}/ideas/{number}/proposal/accept",
            &format!("{p}/ideas/{}/proposal/accept", w.proposals[0].0),
            200,
        )
        .body(
            json!({"proposal_id": w.proposals[0].1}),
            json!({"proposal_id": 0}),
        ),
        sample(
            "POST",
            "/projects/{key}/ideas/{number}/proposal/refuse",
            &format!("{p}/ideas/{}/proposal/refuse", w.proposals[1].0),
            200,
        )
        .body(
            json!({"proposal_id": w.proposals[1].1, "reason": "Too big"}),
            json!({"proposal_id": w.proposals[1].1, "reason": "Too small"}),
        ),
        // Before the questions: they make a new version of the same idea.
        sample(
            "POST",
            "/projects/{key}/ideas/{number}/discovery",
            &format!("{p}/ideas/{}/discovery", w.unplanned[0].0),
            201,
        )
        .body(
            discovery_of(w.unplanned[0].2, "Nothing yet"),
            discovery_of(w.unplanned[0].2, "Something else"),
        ),
        sample(
            "POST",
            "/projects/{key}/ideas/{number}/questions",
            &format!("{p}/ideas/{}/questions", w.unplanned[0].0),
            201,
        )
        .body(
            json!({"version": w.unplanned[0].2, "questions": ["For whom?"]}),
            json!({"version": w.unplanned[0].2, "questions": ["By when?"]}),
        ),
        sample(
            "POST",
            "/projects/{key}/ideas/{number}/proposal",
            &format!("{p}/ideas/{}/proposal", w.unplanned[1].0),
            201,
        )
        .body(
            proposal_of(w.unplanned[1].2, w.unplanned[1].1, "Proposed"),
            proposal_of(w.unplanned[1].2, w.unplanned[1].1, "Proposed, other"),
        ),
        // Before a new evaluation: that would make this one stale.
        sample(
            "POST",
            "/projects/{key}/ideas/{number}/evaluation/{id}/confirm",
            &format!("{p}/ideas/{}/evaluation/{}/confirm", w.delivered.0, w.delivered.1),
            200,
        ),
        sample(
            "POST",
            "/projects/{key}/ideas/{number}/evaluation",
            &format!("{p}/ideas/{}/evaluation", w.delivered.0),
            201,
        )
        .body(
            evaluation_of("Works as asked"),
            evaluation_of("Works, mostly"),
        ),
        sample(
            "POST",
            "/projects/{key}/ideas/{number}/plan-again",
            &format!("/projects/TPL/ideas/{}/plan-again", w.waiting),
            200,
        ),
        sample(
            "POST",
            "/projects/{key}/initiatives/{id}/plan-again",
            &format!(
                "/projects/TPL/initiatives/{}/plan-again",
                w.by_initiative.waiting
            ),
            200,
        ),
        sample(
            "POST",
            "/projects/{key}/initiatives/{id}/proposal/accept",
            &format!(
                "{p}/initiatives/{}/proposal/accept",
                w.by_initiative.proposals[0].0
            ),
            200,
        )
        .body(
            json!({"proposal_id": w.by_initiative.proposals[0].1}),
            json!({"proposal_id": 0}),
        ),
        sample(
            "POST",
            "/projects/{key}/initiatives/{id}/proposal/refuse",
            &format!(
                "{p}/initiatives/{}/proposal/refuse",
                w.by_initiative.proposals[1].0
            ),
            200,
        )
        .body(
            json!({"proposal_id": w.by_initiative.proposals[1].1, "reason": "Too big"}),
            json!({"proposal_id": w.by_initiative.proposals[1].1, "reason": "Too small"}),
        ),
        sample(
            "POST",
            "/projects/{key}/initiatives/{id}/discovery",
            &format!(
                "{p}/initiatives/{}/discovery",
                w.by_initiative.unplanned[0].0
            ),
            201,
        )
        .body(
            discovery_of(w.by_initiative.unplanned[0].2, "Nothing yet"),
            discovery_of(w.by_initiative.unplanned[0].2, "Something else"),
        ),
        sample(
            "POST",
            "/projects/{key}/initiatives/{id}/questions",
            &format!(
                "{p}/initiatives/{}/questions",
                w.by_initiative.unplanned[0].0
            ),
            201,
        )
        .body(
            json!({"version": w.by_initiative.unplanned[0].2, "questions": ["For whom?"]}),
            json!({"version": w.by_initiative.unplanned[0].2, "questions": ["By when?"]}),
        ),
        sample(
            "POST",
            "/projects/{key}/initiatives/{id}/proposal",
            &format!(
                "{p}/initiatives/{}/proposal",
                w.by_initiative.unplanned[1].0
            ),
            201,
        )
        .body(
            proposal_of(
                w.by_initiative.unplanned[1].2,
                w.by_initiative.unplanned[1].1,
                "By initiative",
            ),
            proposal_of(
                w.by_initiative.unplanned[1].2,
                w.by_initiative.unplanned[1].1,
                "By initiative, other",
            ),
        ),
        sample(
            "PUT",
            "/projects/{key}/ideas/{number}/auto-accept",
            &format!("{p}/ideas/1/auto-accept"),
            200,
        ),
        sample(
            "DELETE",
            "/projects/{key}/ideas/{number}/auto-accept",
            &format!("{p}/ideas/1/auto-accept"),
            200,
        ),
        sample(
            "PUT",
            "/projects/{key}/idea-approvers/{user}",
            &format!("{p}/idea-approvers/1"),
            200,
        ),
        sample(
            "DELETE",
            "/projects/{key}/idea-approvers/{user}",
            &format!("{p}/idea-approvers/1"),
            200,
        ),
        sample(
            "POST",
            "/projects/{key}/initiatives",
            &format!("{p}/initiatives"),
            201,
        )
        .body(json!({"name": "Init"}), json!({"name": "Init two"})),
        sample(
            "PATCH",
            "/projects/{key}/initiatives/{id}",
            &format!("{p}/initiatives/{}", w.init_patch),
            200,
        )
        .body(
            json!({"name": "Renamed init"}),
            json!({"name": "Other init"}),
        ),
        sample(
            "DELETE",
            "/projects/{key}/initiatives/{id}",
            &format!("{p}/initiatives/{}", w.init_delete),
            204,
        ),
        sample(
            "POST",
            "/projects/{key}/initiatives/{id}/approve",
            &format!("{p}/initiatives/{}/approve", w.init_sketch),
            200,
        )
        .body(json!({}), json!({"version": 99})),
        sample(
            "POST",
            "/projects/{key}/initiatives/{id}/requirements",
            &format!("{p}/initiatives/{}/requirements", w.init_sketch),
            201,
        )
        .body(
            json!({"text": "third", "kind": "should"}),
            json!({"text": "other", "kind": "should"}),
        ),
        sample(
            "PATCH",
            "/projects/{key}/initiatives/{id}/requirements/{requirement}",
            &format!("{p}/initiatives/{}/requirements/1", w.init_sketch),
            200,
        )
        .body(json!({"status": "covered"}), json!({"status": "answered"})),
        sample(
            "POST",
            "/projects/{key}/initiatives/{id}/requirements/{requirement}/move",
            &format!("{p}/initiatives/{}/requirements/1/move", w.init_sketch),
            200,
        )
        .body(json!({"direction": "down"}), json!({"direction": "up"})),
        sample(
            "DELETE",
            "/projects/{key}/initiatives/{id}/requirements/{requirement}",
            &format!("{p}/initiatives/{}/requirements/2", w.init_sketch),
            204,
        ),
        sample(
            "POST",
            "/projects/{key}/initiatives/{id}/links",
            &format!("{p}/initiatives/{}/links", w.init_sketch),
            201,
        )
        .body(
            json!({"kind": "refines", "to": w.init_patch}),
            json!({"kind": "part_of", "to": w.init_patch}),
        ),
        sample(
            "DELETE",
            "/projects/{key}/initiatives/{id}/links/{link}",
            &format!("{p}/initiatives/{}/links/1", w.init_sketch),
            204,
        ),
        sample(
            "POST",
            "/projects/{key}/documents",
            &format!("{p}/documents"),
            201,
        )
        .body(json!({"title": "New doc"}), json!({"title": "Other doc"})),
        sample(
            "PATCH",
            "/projects/{key}/documents/{id}",
            &format!("{p}/documents/{}", d(0)),
            200,
        )
        .body(json!({"title": "Doc one"}), json!({"title": "Doc uno"})),
        sample(
            "POST",
            "/projects/{key}/documents/{id}/move",
            &format!("{p}/documents/{}/move", d(1)),
            200,
        )
        .body(json!({"parent": d(0)}), json!({"parent": null})),
        sample(
            "POST",
            "/projects/{key}/documents/{id}/archive",
            &format!("{p}/documents/{}/archive", d(2)),
            200,
        ),
        sample(
            "POST",
            "/projects/{key}/documents/{id}/unarchive",
            &format!("{p}/documents/{}/unarchive", d(3)),
            200,
        ),
        sample(
            "POST",
            "/projects/{key}/documents/{id}/restore",
            &format!("{p}/documents/{}/restore", d(4)),
            200,
        )
        .body(json!({"revision": 1}), json!({"revision": 2})),
        sample(
            "POST",
            "/projects/{key}/documents/{id}/links",
            &format!("{p}/documents/{}/links", d(5)),
            201,
        )
        .body(json!({"issue": 1}), json!({"issue": 2})),
        sample(
            "DELETE",
            "/projects/{key}/documents/{id}/links/{link_id}",
            &format!("{p}/documents/{}/links/{}", d(6), w.doc_link),
            204,
        ),
        sample("PUT", "/consumers/{name}", "/consumers/fresh", 201)
            .body(json!({"start": "beginning"}), json!({"start": "latest"})),
        sample("DELETE", "/consumers/{name}", "/consumers/gone", 204),
        sample(
            "POST",
            "/consumers/{name}/ack",
            "/consumers/reader/ack",
            200,
        )
        .body(json!({"up_to": w.last_event}), json!({"up_to": 1})),
    ]
}

fn mutating(method: &str) -> bool {
    matches!(method, "POST" | "PUT" | "PATCH" | "DELETE")
}

/// A concrete path for a route template, for the exclusion check.
fn concrete(template: &str) -> String {
    format!(
        "/api/v1{}",
        template
            .replace("{key}", "TRK")
            .replace('{', "1")
            .replace('}', "")
    )
}

fn strip_secret(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for field in [
                "key",
                "secret",
                "code",
                "key_replayed",
                "key_prefix",
                "message",
                "prefix",
            ] {
                map.remove(field);
            }
            map.values_mut().for_each(strip_secret);
        }
        Value::Array(items) => items.iter_mut().for_each(strip_secret),
        _ => {}
    }
}

#[tokio::test]
async fn every_mutating_endpoint_applies_a_repeated_request_id_once() {
    let s = Server::start().await;
    let w = build_world(&s).await;
    let all = samples(&w);

    // A route added to the table without a sample, or an exclusion nobody
    // documented, fails here.
    let table: BTreeSet<(String, String)> = api_endpoints()
        .into_iter()
        .filter(|e| mutating(e.method) && !e.public)
        .filter(|e| !idem::excluded(&Method::POST, &concrete(e.path)) || e.method != "POST")
        .map(|e| (e.method.to_string(), e.path.to_string()))
        .collect();
    let covered: BTreeSet<(String, String)> = all
        .iter()
        .map(|x| (x.method.to_string(), x.template.to_string()))
        .collect();
    assert_eq!(
        table, covered,
        "every mutating route needs a sample here (or an entry in idem::excluded)"
    );

    for (n, x) in all.iter().enumerate() {
        let what = format!("{} {}", x.method, x.path);
        let id = format!("request-{n:04}");
        let before = s.dump().await;

        let bearer = x.bearer.as_deref().unwrap_or(&s.key);
        let first = s
            .send(bearer, x.method, &x.path, x.body.as_ref(), Some(&id))
            .await;
        assert_eq!(first.status, x.status, "{what}: {}", first.body);
        assert!(!first.replayed(), "{what}: the first call is not a replay");
        s.settle_runs(w.run_cancel).await;
        let applied = s.dump().await;
        assert_ne!(applied, before, "{what}: the sample changes something");

        let second = s
            .send(bearer, x.method, &x.path, x.body.as_ref(), Some(&id))
            .await;
        assert_eq!(second.status, first.status, "{what}");
        assert!(second.replayed(), "{what}: the second call is a replay");
        assert_unchanged(
            &applied,
            &s.dump().await,
            &format!("{what}: a replay changes nothing and writes no event"),
        );
        if x.secret {
            let mut original = first.json();
            let mut replay = second.json();
            // API keys answer in "key", webhooks in "secret", pairing codes
            // in "code".
            let field = if original.get("secret").is_some() {
                "secret"
            } else if original.get("code").is_some() {
                "code"
            } else {
                "key"
            };
            let secret = original[field].as_str().unwrap_or_default().to_string();
            let pairing_code = field == "code" && secret.len() == 9 && secret.contains('-');
            assert!(
                secret.starts_with("aur_") || secret.starts_with("whsec_") || pairing_code,
                "{what}: {original}"
            );
            assert_eq!(replay[field], Value::Null, "{what}");
            assert_eq!(replay["key_replayed"], true, "{what}");
            assert!(replay["message"].is_string(), "{what}");
            assert!(!second.body.contains(&secret), "{what}");
            strip_secret(&mut original);
            strip_secret(&mut replay);
            assert_eq!(original, replay, "{what}");
        } else {
            assert_eq!(second.body, first.body, "{what}");
        }

        let other_body = x.alt.clone().unwrap_or_else(|| json!({"alt": true}));
        let different = s
            .send(bearer, x.method, &x.path, Some(&other_body), Some(&id))
            .await;
        assert_eq!(different.status, 422, "{what}: {}", different.body);
        assert_eq!(different.json()["error"], MISMATCH, "{what}");
        assert!(!different.replayed(), "{what}");
        assert_eq!(
            s.dump().await,
            applied,
            "{what}: the refusal changes nothing"
        );

        // The same id from another user is another request.
        let other = s
            .send(&s.other_key, x.method, &x.path, x.body.as_ref(), Some(&id))
            .await;
        assert!(!other.replayed(), "{what}: ids are per user");
        s.settle_runs(w.run_cancel).await;
        assert_ne!(
            other.json_or_null()["error"],
            MISMATCH,
            "{what}: ids are per user"
        );
    }

    let rows = s.request_log_rows().await;
    assert!(rows >= all.len() as i64, "one row per sample, got {rows}");
    let leaked: i64 = s
        .store
        .read(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM request_log
                 WHERE response_body LIKE '%aur\\_%' ESCAPE '\\'
                    OR fingerprint LIKE '%aur\\_%' ESCAPE '\\'
                    OR request_id LIKE '%aur\\_%' ESCAPE '\\'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(leaked, 0, "no API key text is stored in the request log");
}

impl Resp {
    fn json_or_null(&self) -> Value {
        serde_json::from_str(self.body.trim()).unwrap_or(Value::Null)
    }
}

#[tokio::test]
async fn the_same_id_by_two_users_makes_two_issues_and_each_user_replays_alone() {
    let s = Server::start().await;
    let w = build_world(&s).await;
    let path = "/api/v1/projects/TRK/issues";
    let body = json!({"title": "Same", "type_id": w.task});
    let before = s.issue_count("TRK").await;

    let a1 = s
        .call("POST", path, Some(&body), Some("shared-id-0001"))
        .await;
    let b1 = s
        .send(
            &s.other_key,
            "POST",
            path,
            Some(&body),
            Some("shared-id-0001"),
        )
        .await;
    assert_eq!((a1.status, b1.status), (201, 201));
    assert!(!a1.replayed() && !b1.replayed());
    assert_ne!(a1.json()["number"], b1.json()["number"]);
    assert_eq!(s.issue_count("TRK").await, before + 2);

    let a2 = s
        .call("POST", path, Some(&body), Some("shared-id-0001"))
        .await;
    let b2 = s
        .send(
            &s.other_key,
            "POST",
            path,
            Some(&body),
            Some("shared-id-0001"),
        )
        .await;
    assert!(a2.replayed() && b2.replayed());
    assert_eq!(a2.body, a1.body);
    assert_eq!(b2.body, b1.body);
    assert_eq!(s.issue_count("TRK").await, before + 2);
}

#[tokio::test]
async fn ids_are_optional_and_have_a_format() {
    let s = Server::start().await;
    let w = build_world(&s).await;
    let path = "/api/v1/projects/TRK/issues";
    let body = json!({"title": "No id", "type_id": w.task});
    let before = s.issue_count("TRK").await;

    // No id: exactly as before, every call applies.
    for _ in 0..2 {
        let resp = s.call("POST", path, Some(&body), None).await;
        assert_eq!(resp.status, 201);
        assert!(!resp.replayed());
    }
    assert_eq!(s.issue_count("TRK").await, before + 2);
    assert_eq!(s.request_log_rows().await, 0);

    for bad in [
        "short",
        "has space in it",
        "bad/slash-0001",
        &"x".repeat(129),
    ] {
        let resp = s.call("POST", path, Some(&body), Some(bad)).await;
        assert_eq!(resp.status, 422, "{bad}: {}", resp.body);
        assert!(
            resp.json()["error"]
                .as_str()
                .unwrap()
                .contains("request id")
        );
    }
    assert_eq!(
        s.issue_count("TRK").await,
        before + 2,
        "nothing was applied"
    );

    let longest = "x".repeat(128);
    for good in ["abcdefgh", "a.b_c:d-e", longest.as_str()] {
        let resp = s.call("POST", path, Some(&body), Some(good)).await;
        assert_eq!(resp.status, 201, "{good}: {}", resp.body);
    }

    // A read ignores the header.
    let list = s.call("GET", path, None, Some("read-id-0001")).await;
    assert_eq!(list.status, 200);
    assert!(!list.replayed());
}

#[tokio::test]
async fn the_excluded_writes_ignore_the_header() {
    let s = Server::start().await;
    build_world(&s).await;
    let rows = s.request_log_rows().await;
    for id in ["read-id-0001", "bad"] {
        for _ in 0..2 {
            let preview = s
                .call(
                    "POST",
                    "/api/v1/projects/TRK/documents/preview",
                    Some(&json!({"body": "# hi"})),
                    Some(id),
                )
                .await;
            assert_eq!(preview.status, 200, "{}", preview.body);
            assert!(!preview.replayed());
            let prompt = s
                .call(
                    "POST",
                    &format!("/api/v1/agents/{}/prompt-preview", 1),
                    Some(&json!({"project": "TRK", "number": 1, "template": "{{issue.key}}"})),
                    Some(id),
                )
                .await;
            assert!(
                prompt.status == 200 || prompt.status == 404,
                "{}",
                prompt.body
            );
            assert!(!prompt.replayed());
            let out = s
                .call("POST", "/api/v1/auth/sign-out", None, Some(id))
                .await;
            assert_eq!(out.status, 204);
            assert!(!out.replayed());
        }
    }
    assert_eq!(s.request_log_rows().await, rows);
}

#[tokio::test]
async fn a_failed_attempt_is_not_remembered_so_the_retry_runs() {
    let s = Server::start().await;
    let path = "/api/v1/projects/LATE/issues";
    let body = json!({"title": "Late"});

    let failed = s
        .call("POST", path, Some(&body), Some("late-id-0001"))
        .await;
    assert_eq!(failed.status, 404, "{}", failed.body);
    assert_eq!(s.request_log_rows().await, 0);

    s.ok(
        "POST",
        "/api/v1/projects",
        Some(json!({"key": "LATE", "name": "Late"})),
    )
    .await;
    s.ok(
        "POST",
        "/api/v1/projects/LATE/issue-types",
        Some(json!({"name": "Task"})),
    )
    .await;
    let retry = s
        .call("POST", path, Some(&body), Some("late-id-0001"))
        .await;
    assert_eq!(retry.status, 201, "{}", retry.body);
    assert!(!retry.replayed());
    let again = s
        .call("POST", path, Some(&body), Some("late-id-0001"))
        .await;
    assert!(again.replayed());
    assert_eq!(s.issue_count("LATE").await, 1);
}

#[tokio::test]
async fn json_key_order_and_spacing_do_not_make_a_different_request() {
    let s = Server::start().await;
    let w = build_world(&s).await;
    let path = "/api/v1/projects/TRK/issues";
    let one = json!({"title": "Ordered", "type_id": w.task});
    let mut stream = TcpStream::connect(s.addr).await.unwrap();
    let reordered = format!("{{ \"type_id\": {},   \"title\": \"Ordered\" }}", w.task);
    let first = s
        .call("POST", path, Some(&one), Some("order-id-0001"))
        .await;
    stream
        .write_all(
            format!(
                "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
                 Authorization: Bearer {}\r\nIdempotency-Key: order-id-0001\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{reordered}",
                s.key,
                reordered.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    let raw = raw.to_ascii_lowercase();
    assert!(raw.starts_with("http/1.1 201"), "{raw}");
    assert!(raw.contains("idempotent-replay: true"), "{raw}");
    assert_eq!(first.status, 201);
}

#[tokio::test]
async fn parallel_identical_requests_apply_once_and_all_get_the_same_answer() {
    let s = std::sync::Arc::new(Server::start().await);
    let w = build_world(&s).await;
    let before = s.issue_count("TRK").await;
    let body = json!({"title": "Parallel", "type_id": w.task});

    let mut tasks = Vec::new();
    for _ in 0..8 {
        let s = s.clone();
        let body = body.clone();
        tasks.push(tokio::spawn(async move {
            s.call(
                "POST",
                "/api/v1/projects/TRK/issues",
                Some(&body),
                Some("parallel-id-0001"),
            )
            .await
        }));
    }
    let mut answers = Vec::new();
    for task in tasks {
        answers.push(task.await.unwrap());
    }
    assert!(answers.iter().all(|a| a.status == 201));
    assert_eq!(
        answers.iter().filter(|a| !a.replayed()).count(),
        1,
        "exactly one request did the work"
    );
    assert!(answers.iter().all(|a| a.body == answers[0].body));
    assert_eq!(s.issue_count("TRK").await, before + 1);
}

#[tokio::test]
async fn an_id_that_expired_is_a_new_request_and_the_purge_removes_it() {
    let s = Server::start().await;
    let w = build_world(&s).await;
    let path = "/api/v1/projects/TRK/issues";
    let body = json!({"title": "Old", "type_id": w.task});
    let before = s.issue_count("TRK").await;

    let first = s
        .call("POST", path, Some(&body), Some("expiry-id-0001"))
        .await;
    assert_eq!(first.status, 201);
    // Age the row past the retention (the wall clock is not injectable here).
    s.store
        .write(|tx| {
            Ok(tx.execute(
                "UPDATE request_log SET created = created - ?1",
                [s_week_millis() + 1_000],
            )?)
        })
        .await
        .unwrap();

    let second = s
        .call("POST", path, Some(&body), Some("expiry-id-0001"))
        .await;
    assert_eq!(second.status, 201);
    assert!(!second.replayed(), "after the retention the id is free");
    assert_eq!(s.issue_count("TRK").await, before + 2);
    let third = s
        .call("POST", path, Some(&body), Some("expiry-id-0001"))
        .await;
    assert!(third.replayed(), "and it is remembered again");

    s.store
        .write(|tx| {
            Ok(tx.execute(
                "UPDATE request_log SET created = created - ?1",
                [s_week_millis() + 1_000],
            )?)
        })
        .await
        .unwrap();
    let rows = s.request_log_rows().await;
    assert!(rows > 0);
    let removed = s.store.purge_request_log(aurora_store::now_millis()).await;
    assert_eq!(removed.unwrap() as i64, rows);
    assert_eq!(s.request_log_rows().await, 0);
}

fn s_week_millis() -> i64 {
    7 * 24 * 60 * 60 * 1000
}

#[tokio::test]
async fn a_response_too_large_to_keep_is_replayed_as_a_note() {
    let s = Server::start().await;
    build_world(&s).await;
    let path = "/api/v1/projects/TRK/documents";
    // Two bytes per character: over 256 KiB on the wire, under the 200000 character limit.
    let body = json!({"title": "Big", "body": "\u{e9}".repeat(150_000)});
    let before = s.dump().await;

    let first = s
        .call("POST", path, Some(&body), Some("big-id-00001"))
        .await;
    assert_eq!(
        first.status,
        201,
        "{}",
        &first.body[..first.body.len().min(200)]
    );
    assert!(first.body.len() > 256 * 1024);
    let applied = s.dump().await;
    assert_ne!(applied, before);

    let again = s
        .call("POST", path, Some(&body), Some("big-id-00001"))
        .await;
    assert_eq!(again.status, 201);
    assert!(again.replayed());
    assert_eq!(
        again.json(),
        json!({"replayed": true, "note": "original response too large to replay"})
    );
    assert_eq!(s.dump().await, applied);
}

#[tokio::test]
async fn replaying_a_key_creating_call_never_stores_or_shows_the_key() {
    let s = Server::start().await;
    let body = json!({"name": "ci key"});
    let first = s
        .call("POST", "/api/v1/keys", Some(&body), Some("keyed-id-0001"))
        .await;
    assert_eq!(first.status, 201);
    assert!(first.headers.contains("cache-control: no-store"));
    let secret = first.json()["key"].as_str().unwrap().to_string();
    assert!(secret.starts_with("aur_"));

    let again = s
        .call("POST", "/api/v1/keys", Some(&body), Some("keyed-id-0001"))
        .await;
    assert_eq!(again.status, 201);
    assert!(again.replayed());
    assert!(again.headers.contains("cache-control: no-store"));
    let replay = again.json();
    assert_eq!(replay["key"], Value::Null);
    assert_eq!(replay["key_replayed"], true);
    assert!(replay["message"].as_str().unwrap().contains("shown once"));
    assert_eq!(replay["id"], first.json()["id"]);
    assert!(!again.body.contains(&secret));

    // One key was made, not two.
    let keys = s.ok("GET", "/api/v1/keys", None).await;
    let named = keys
        .as_array()
        .unwrap()
        .iter()
        .filter(|k| k["name"] == "ci key")
        .count();
    assert_eq!(named, 1);

    let stored: Vec<String> = s
        .store
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT request_id || '|' || fingerprint || '|' || COALESCE(response_body, '')
                 FROM request_log",
            )?;
            Ok(stmt
                .query_map([], |r| r.get(0))?
                .collect::<Result<_, _>>()?)
        })
        .await
        .unwrap();
    assert_eq!(stored.len(), 1);
    assert!(!stored[0].contains("aur_"), "{}", stored[0]);
    assert!(!stored[0].contains(&secret));
}

// ---- MCP ----

fn tool_text(result: &Value) -> String {
    result["content"][0]["text"].as_str().unwrap().to_string()
}

fn replayed(result: &Value) -> bool {
    result["_meta"]["idempotent_replay"] == true
}

#[tokio::test]
async fn every_write_tool_applies_a_repeated_request_id_once() {
    let s = Server::start().await;
    let w = build_world(&s).await;
    // No tool case needs the queued runs, and the runner records a new blocker
    // on one at a time of its own, between two dumps.
    for run in [w.run_held, w.run_waiting] {
        s.ok("POST", &format!("/api/v1/runs/{run}/cancel"), None)
            .await;
    }
    let tools = s
        .call(
            "POST",
            "/mcp",
            Some(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})),
            None,
        )
        .await
        .json();
    let mut write_tools = BTreeSet::new();
    for tool in tools["result"]["tools"].as_array().unwrap() {
        if tool["annotations"]["readOnlyHint"] == false {
            let name = tool["name"].as_str().unwrap().to_string();
            assert!(
                tool["inputSchema"]["properties"]["request_id"].is_object(),
                "{name} must declare request_id"
            );
            // Only a running run's own key may call it; `mcp_api` covers
            // its repeat.
            if name != "attach_artifact" {
                write_tools.insert(name);
            }
        } else {
            let name = tool["name"].as_str().unwrap();
            assert!(
                tool["inputSchema"]["properties"]["request_id"].is_null(),
                "{name} is a read tool"
            );
        }
    }

    s.ok(
        "POST",
        "/api/v1/projects/TRG/issues/1/removal",
        Some(json!({"request": {"reason": "not needed"}})),
    )
    .await;

    let cases: Vec<(&str, Value, Value)> = vec![
        (
            "review_removal",
            json!({"issue": "TRG-1", "recommended": 1, "why": "still wanted",
                "options": [{"kind": "keep", "reason": "wanted"}]}),
            json!({"issue": "TRG-1", "recommended": 1, "why": "other",
                "options": [{"kind": "keep", "reason": "wanted"}]}),
        ),
        (
            "create_issue",
            json!({"project": "TRK", "title": "From MCP", "type": "Task"}),
            json!({"project": "TRK", "title": "From MCP, other", "type": "Task"}),
        ),
        (
            "create_follow_up",
            json!({"issue": "TRK-8", "context_id": w.project_context, "title": "From MCP"}),
            json!({"issue": "TRK-8", "context_id": w.project_context, "title": "From MCP, other"}),
        ),
        (
            "update_issue",
            json!({"issue": "TRK-1", "title": "Updated by MCP"}),
            json!({"issue": "TRK-1", "title": "Updated by MCP, other"}),
        ),
        (
            "move_issue",
            json!({"issue": "TRK-2", "state_type": "started"}),
            json!({"issue": "TRK-2", "state_type": "completed"}),
        ),
        (
            "triage_issue",
            json!({"issue": "TRG-2", "outcome": "backlog", "reason": "later"}),
            json!({"issue": "TRG-2", "outcome": "reject", "reason": "no"}),
        ),
        (
            "archive_issue",
            json!({"issue": "TRK-3"}),
            json!({"issue": "TRK-5"}),
        ),
        (
            "unarchive_issue",
            json!({"issue": "TRK-4"}),
            json!({"issue": "TRK-5"}),
        ),
        (
            "add_comment",
            json!({"issue": "TRK-9", "body": "from MCP"}),
            json!({"issue": "TRK-9", "body": "from MCP, other"}),
        ),
        (
            "edit_comment",
            json!({"project": "TRK", "comment_id": w.comment_edit, "body": "mcp edit"}),
            json!({"project": "TRK", "comment_id": w.comment_edit, "body": "mcp edit two"}),
        ),
        (
            "delete_comment",
            json!({"project": "TRK", "comment_id": w.comment_delete}),
            json!({"project": "TRK", "comment_id": w.comment_edit}),
        ),
        (
            "link_issues",
            json!({"issue": "TRK-5", "to": 6, "kind": "relates"}),
            json!({"issue": "TRK-5", "to": 6, "kind": "blocks"}),
        ),
        (
            "integrate_change",
            json!({"issue": "INT-1"}),
            json!({"project": "INT", "number": 1}),
        ),
        (
            "open_review",
            json!({"issue": "REV-1"}),
            json!({"project": "REV", "number": 1}),
        ),
        (
            "request_reviewer",
            json!({"issue": "REV-1", "review": w.review, "user_id": w.reviewers[0]}),
            json!({"issue": "REV-1", "review": w.review, "user_id": w.reviewers[1]}),
        ),
        (
            "decide_review",
            json!({"issue": "REV-1", "review": w.review, "decision": "approve"}),
            json!({"issue": "REV-1", "review": w.review, "decision": "request_changes"}),
        ),
        (
            "add_review_comment",
            json!({"issue": "REV-2", "review": w.commented_review, "body": "general"}),
            json!({"issue": "REV-2", "review": w.commented_review, "body": "other"}),
        ),
        (
            "edit_review_comment",
            json!({"issue": "REV-2", "review": w.commented_review,
                   "comment": w.review_thread, "body": "edited"}),
            json!({"issue": "REV-2", "review": w.commented_review,
                   "comment": w.review_thread, "body": "edited again"}),
        ),
        (
            "resolve_review_thread",
            json!({"issue": "REV-2", "review": w.commented_review,
                   "comment": w.review_thread, "resolved": true}),
            json!({"issue": "REV-2", "review": w.commented_review,
                   "comment": w.review_thread, "resolved": false}),
        ),
        (
            "set_issue_areas",
            json!({"issue": "TRK-5", "areas": ["docs"]}),
            json!({"issue": "TRK-5", "areas": ["crates"]}),
        ),
        (
            "set_card_cycle",
            json!({"issue": "TRK-5", "cycle": w.card_cycle}),
            json!({"issue": "TRK-5", "cycle": null}),
        ),
        (
            "pin_coordinator_notes",
            json!({"project": "TRK", "document": w.docs[0]}),
            json!({"project": "TRK", "document": w.docs[1]}),
        ),
        (
            "unpin_coordinator_notes",
            json!({"project": "TRK"}),
            json!({"project": "OTHER"}),
        ),
        (
            "unlink_issues",
            json!({"project": "TRK", "link_id": w.link}),
            json!({"project": "TRK", "link_id": w.link + 1000}),
        ),
        (
            "create_document",
            json!({"project": "TRK", "title": "MCP doc"}),
            json!({"project": "TRK", "title": "MCP doc, other"}),
        ),
        (
            "create_context",
            json!({"agent": w.agent_runs, "name": "mcp context"}),
            json!({"agent": w.agent_runs, "name": "mcp context, other"}),
        ),
        (
            "set_context_rules",
            json!({"agent": w.agent_runs, "rules": [{"kind": "label", "value": "mcp", "context": "Mcp"}]}),
            json!({"agent": w.agent_runs, "rules": [{"kind": "label", "value": "mcp", "context": "Other"}]}),
        ),
        (
            "save_team",
            json!({"sort": "human", "name": "mcp-team"}),
            json!({"sort": "human", "name": "mcp-team-other"}),
        ),
        (
            "save_project_context",
            json!({"project": "TRK", "name": "MCP project context"}),
            json!({"project": "TRK", "name": "Another MCP project context"}),
        ),
        (
            "set_project_context_agent",
            json!({"project": "TRK", "context_id": w.project_context, "agent_id": w.agent_runs}),
            json!({"project": "TRK", "context_id": w.project_context, "agent_id": w.agent_runs, "unlink": true}),
        ),
        (
            "update_context",
            json!({"id": w.contexts[3], "instructions": "mcp text"}),
            json!({"id": w.contexts[3], "instructions": "mcp text, other"}),
        ),
        (
            "reset_context",
            json!({"id": w.contexts[4]}),
            json!({"id": w.contexts[3]}),
        ),
        (
            "approve_context_instructions",
            json!({"id": w.contexts[6], "version": 2}),
            json!({"id": w.contexts[6], "version": 3}),
        ),
        (
            "archive_context",
            json!({"id": w.contexts[5]}),
            json!({"id": w.contexts[3]}),
        ),
        (
            "create_automation",
            // A rule is a workflow, so its name is one of the workflows' too.
            json!({"project": "TRK", "name": "rule-by-mcp", "trigger": "issue.archived",
                   "actions": [{"kind": "comment", "text": "x"}]}),
            json!({"project": "TRK", "name": "rule-by-mcp-other", "trigger": "issue.archived",
                   "actions": [{"kind": "comment", "text": "x"}]}),
        ),
        (
            "update_automation",
            json!({"project": "TRK", "id": w.rules[0], "name": "renamed by mcp"}),
            json!({"project": "TRK", "id": w.rules[0], "name": "renamed by mcp, other"}),
        ),
        (
            "enable_automation",
            json!({"project": "TRK", "id": w.rules[1]}),
            json!({"project": "TRK", "id": w.rules[2]}),
        ),
        (
            "disable_automation",
            json!({"project": "TRK", "id": w.rules[2]}),
            json!({"project": "TRK", "id": w.rules[1]}),
        ),
        (
            "delete_automation",
            json!({"project": "TRK", "id": w.rules[3]}),
            json!({"project": "TRK", "id": w.rules[0]}),
        ),
        (
            "create_workflow",
            json!({"project": "TRK", "definition": workflow("by-mcp", "")}),
            json!({"project": "TRK", "definition": workflow("by-mcp-other", "")}),
        ),
        (
            "import_workflow_template",
            json!({"project": "TRK", "template": template("imported"),
                   "roles": {"Builder": "bot-runs"}}),
            json!({"project": "TRK", "template": template("imported-other"),
                   "roles": {"Builder": "bot-runs"}}),
        ),
        (
            "update_workflow",
            json!({"project": "TRK", "name": "flow-0", "version": 1,
                   "definition": workflow("flow-0", "by mcp")}),
            json!({"project": "TRK", "name": "flow-0", "version": 1,
                   "definition": workflow("flow-0", "by mcp, other")}),
        ),
        (
            "enable_workflow",
            json!({"project": "TRK", "name": "flow-1"}),
            json!({"project": "TRK", "name": "flow-2"}),
        ),
        (
            "disable_workflow",
            json!({"project": "TRK", "name": "flow-2"}),
            json!({"project": "TRK", "name": "flow-1"}),
        ),
        (
            "delete_workflow",
            json!({"project": "TRK", "name": "flow-3"}),
            json!({"project": "TRK", "name": "flow-0"}),
        ),
        (
            "pause_workflow",
            json!({"project": "TRK", "name": "flow-1", "reason": "wait"}),
            json!({"project": "TRK", "name": "flow-1", "reason": "wait longer"}),
        ),
        (
            "resume_workflow",
            json!({"project": "TRK", "name": "flow-1"}),
            json!({"project": "TRK", "name": "flow-2"}),
        ),
        (
            "create_webhook",
            json!({"project": "TRK", "name": "by-mcp", "url": "https://hooks.example.com/m",
                   "kinds": ["issue.*"]}),
            json!({"project": "TRK", "name": "by-mcp-other", "url": "https://hooks.example.com/m",
                   "kinds": ["issue.*"]}),
        ),
        (
            "update_webhook",
            json!({"project": "TRK", "id": w.hooks[0], "name": "renamed by mcp"}),
            json!({"project": "TRK", "id": w.hooks[0], "name": "renamed by mcp, other"}),
        ),
        (
            "enable_webhook",
            json!({"project": "TRK", "id": w.hooks[1]}),
            json!({"project": "TRK", "id": w.hooks[2]}),
        ),
        (
            "disable_webhook",
            json!({"project": "TRK", "id": w.hooks[2]}),
            json!({"project": "TRK", "id": w.hooks[1]}),
        ),
        (
            "delete_webhook",
            json!({"project": "TRK", "id": w.hooks[3]}),
            json!({"project": "TRK", "id": w.hooks[0]}),
        ),
        (
            "create_idea",
            json!({"project": "TRK", "title": "MCP idea"}),
            json!({"project": "TRK", "title": "MCP idea, other"}),
        ),
        (
            "update_idea",
            json!({"project": "TRK", "number": 1, "title": "MCP"}),
            json!({"project": "TRK", "number": 1, "title": "MCP, other"}),
        ),
        (
            "move_idea",
            json!({"project": "TRK", "number": 1, "stage": "proposed"}),
            json!({"project": "TRK", "number": 1, "stage": "approved"}),
        ),
        (
            "add_idea_requirement",
            json!({"project": "TRK", "number": 1, "text": "MCP", "kind": "must"}),
            json!({"project": "TRK", "number": 1, "text": "Other", "kind": "must"}),
        ),
        (
            "update_idea_requirement",
            json!({"project": "TRK", "number": 1, "requirement_id": w.idea_requirement,
                "status": "answered"}),
            json!({"project": "TRK", "number": 1, "requirement_id": w.idea_requirement,
                "status": "covered"}),
        ),
        (
            "remove_idea_requirement",
            json!({"project": "TRK", "number": 1, "requirement_id": w.idea_requirement}),
            json!({"project": "TRK", "number": 1, "requirement_id": 2}),
        ),
        (
            "link_ideas",
            json!({"project": "TRK", "number": 1, "kind": "depends_on", "to": 2}),
            json!({"project": "TRK", "number": 1, "kind": "refines", "to": 2}),
        ),
        (
            "unlink_ideas",
            json!({"project": "TRK", "number": 1, "link_id": w.idea_link}),
            json!({"project": "TRK", "number": 1, "link_id": w.idea_link + 1}),
        ),
        (
            "attach_idea_document",
            json!({"project": "TRK", "number": 1, "document_id": w.docs[0]}),
            json!({"project": "TRK", "number": 1, "document_id": w.docs[1]}),
        ),
        (
            "detach_idea_document",
            json!({"project": "TRK", "number": 1, "link_id": w.idea_document}),
            json!({"project": "TRK", "number": 1, "link_id": w.idea_document + 1}),
        ),
        (
            "record_idea_discovery",
            {
                let mut body = discovery_of(w.unplanned[0].2, "Nothing yet");
                body["project"] = json!("TRK");
                body["number"] = json!(w.unplanned[0].0);
                body
            },
            {
                let mut body = discovery_of(w.unplanned[0].2, "Something else");
                body["project"] = json!("TRK");
                body["number"] = json!(w.unplanned[0].0);
                body
            },
        ),
        (
            "ask_idea_questions",
            json!({"project": "TRK", "number": w.unplanned[0].0,
                   "version": w.unplanned[0].2, "questions": ["For whom?"]}),
            json!({"project": "TRK", "number": w.unplanned[0].0,
                   "version": w.unplanned[0].2, "questions": ["By when?"]}),
        ),
        (
            "propose_idea_breakdown",
            {
                let (number, requirement, version) = w.unplanned[1];
                let mut body = proposal_of(version, requirement, "Proposed");
                body["project"] = json!("TRK");
                body["number"] = json!(number);
                body
            },
            {
                let (number, requirement, version) = w.unplanned[1];
                let mut body = proposal_of(version, requirement, "Proposed, other");
                body["project"] = json!("TRK");
                body["number"] = json!(number);
                body
            },
        ),
        // Before a new evaluation: that would make this one stale.
        (
            "confirm_idea_evaluation",
            json!({"project": "TRK", "number": w.delivered.0, "evaluation_id": w.delivered.1}),
            json!({"project": "TRK", "number": w.delivered.0, "evaluation_id": 0}),
        ),
        (
            "evaluate_idea",
            json!({"project": "TRK", "number": w.delivered.0, "note": "Works as asked"}),
            json!({"project": "TRK", "number": w.delivered.0, "note": "Works, mostly"}),
        ),
        (
            "accept_idea_proposal",
            json!({"project": "TRK", "number": w.proposals[0].0,
                   "proposal_id": w.proposals[0].1}),
            json!({"project": "TRK", "number": w.proposals[0].0, "proposal_id": 0}),
        ),
        (
            "refuse_idea_proposal",
            json!({"project": "TRK", "number": w.proposals[1].0,
                   "proposal_id": w.proposals[1].1, "reason": "Too big"}),
            json!({"project": "TRK", "number": w.proposals[1].0,
                   "proposal_id": w.proposals[1].1, "reason": "Too small"}),
        ),
        (
            "decide_idea_open_tasks",
            json!({"project": "TRK", "number": w.dropped, "choice": "keep"}),
            json!({"project": "TRK", "number": w.dropped, "choice": "park"}),
        ),
        (
            "set_idea_approver",
            json!({"project": "TRK", "user_id": 1, "approver": true}),
            json!({"project": "TRK", "user_id": 1, "approver": false}),
        ),
        (
            "update_document",
            json!({"project": "TRK", "id": w.docs[0], "title": "MCP retitled"}),
            json!({"project": "TRK", "id": w.docs[0], "title": "MCP retitled, other"}),
        ),
        (
            "create_initiative",
            json!({"project": "TRK", "name": "MCP sketch", "status": "proposed"}),
            json!({"project": "TRK", "name": "MCP sketch, other"}),
        ),
        (
            "update_initiative",
            json!({"project": "TRK", "id": w.init_sketch, "description": "MCP"}),
            json!({"project": "TRK", "id": w.init_sketch, "description": "MCP, other"}),
        ),
        (
            "add_initiative_requirement",
            json!({"project": "TRK", "id": w.init_sketch, "text": "MCP", "kind": "question"}),
            json!({"project": "TRK", "id": w.init_sketch, "text": "Other", "kind": "question"}),
        ),
        (
            "update_initiative_requirement",
            json!({"project": "TRK", "id": w.init_sketch, "requirement_id": 1,
                   "status": "answered"}),
            json!({"project": "TRK", "id": w.init_sketch, "requirement_id": 1,
                   "status": "covered"}),
        ),
        (
            "move_initiative_requirement",
            json!({"project": "TRK", "id": w.init_sketch, "requirement_id": 1,
                   "direction": "down"}),
            json!({"project": "TRK", "id": w.init_sketch, "requirement_id": 1,
                   "direction": "up"}),
        ),
        (
            "remove_initiative_requirement",
            json!({"project": "TRK", "id": w.init_sketch, "requirement_id": 2}),
            json!({"project": "TRK", "id": w.init_sketch, "requirement_id": 1}),
        ),
        (
            "link_initiatives",
            json!({"project": "TRK", "id": w.init_sketch, "kind": "refines", "to": w.init_patch}),
            json!({"project": "TRK", "id": w.init_sketch, "kind": "part_of", "to": w.init_patch}),
        ),
        (
            "unlink_initiatives",
            json!({"project": "TRK", "id": w.init_sketch, "link_id": 1}),
            json!({"project": "TRK", "id": w.init_sketch, "link_id": 2}),
        ),
    ];
    let covered: BTreeSet<String> = cases.iter().map(|(name, _, _)| name.to_string()).collect();
    assert_eq!(write_tools, covered, "every write tool needs a case here");

    for (n, (tool, arguments, other)) in cases.into_iter().enumerate() {
        let id = format!("mcp-request-{n:04}");
        let mut with_id = arguments.clone();
        with_id["request_id"] = json!(id);
        let before = s.dump().await;

        let first = s.mcp(tool, with_id.clone()).await;
        assert_eq!(first["isError"], false, "{tool}: {first}");
        assert!(!replayed(&first), "{tool}");
        let applied = s.dump().await;
        assert_ne!(applied, before, "{tool}: the case changes something");

        let second = s.mcp(tool, with_id.clone()).await;
        assert_eq!(second["isError"], false, "{tool}: {second}");
        assert!(replayed(&second), "{tool}: the second call is a replay");
        if tool == "create_webhook" {
            // The secret is shown once: the replay says so and never repeats it.
            let secret = first["structuredContent"]["secret"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            assert!(secret.starts_with("whsec_"), "{tool}: {first}");
            let mut original = first["structuredContent"].clone();
            let mut replay = second["structuredContent"].clone();
            assert_eq!(replay["secret"], Value::Null, "{tool}");
            assert_eq!(replay["secret_replayed"], true, "{tool}");
            assert!(!second.to_string().contains(&secret), "{tool}");
            for data in [&mut original, &mut replay] {
                if let Some(map) = data.as_object_mut() {
                    for field in ["secret", "secret_replayed", "message"] {
                        map.remove(field);
                    }
                }
            }
            assert_eq!(original, replay, "{tool}");
            assert_eq!(second["content"][0], first["content"][0], "{tool}");
        } else {
            assert_eq!(
                second["structuredContent"], first["structuredContent"],
                "{tool}"
            );
            assert_eq!(second["content"], first["content"], "{tool}");
        }
        assert_unchanged(
            &applied,
            &s.dump().await,
            &format!("{tool}: a replay changes nothing"),
        );

        let mut changed = other;
        changed["request_id"] = json!(id);
        let different = s.mcp(tool, changed).await;
        assert_eq!(different["isError"], true, "{tool}");
        assert!(tool_text(&different).contains(MISMATCH), "{tool}");
        assert_eq!(s.dump().await, applied, "{tool}");
    }
}

#[tokio::test]
async fn mcp_tool_errors_are_not_remembered_and_bad_ids_are_refused() {
    let s = Server::start().await;
    let w = build_world(&s).await;
    // The card after the last one the world makes.
    let call = json!({"issue": "TRK-14", "body": "late comment", "request_id": "mcp-late-0001"});

    let failed = s.mcp("add_comment", call.clone()).await;
    assert_eq!(failed["isError"], true, "{failed}");
    assert_eq!(s.request_log_rows().await, 0);

    s.mcp(
        "create_issue",
        json!({"project": "TRK", "title": "Thirteen", "type_id": w.task}),
    )
    .await;
    let retry = s.mcp("add_comment", call.clone()).await;
    assert_eq!(retry["isError"], false, "{retry}");
    assert!(!replayed(&retry));
    let again = s.mcp("add_comment", call).await;
    assert!(replayed(&again));
    assert_eq!(s.request_log_rows().await, 1);

    let short = s
        .mcp(
            "add_comment",
            json!({"issue": "TRK-1", "body": "x", "request_id": "short"}),
        )
        .await;
    assert_eq!(short["isError"], true);
    assert!(tool_text(&short).contains("request id"), "{short}");
    let wrong_type = s
        .mcp(
            "add_comment",
            json!({"issue": "TRK-1", "body": "x", "request_id": 12345678}),
        )
        .await;
    assert_eq!(wrong_type["isError"], true);

    // A read tool does not take one.
    let read = s
        .mcp(
            "get_issue",
            json!({"issue": "TRK-1", "request_id": "read-id-0001"}),
        )
        .await;
    assert_eq!(read["isError"], true);
    assert!(tool_text(&read).contains("unknown argument"), "{read}");

    // No id: every call applies, as before.
    let before = s.dump().await;
    for _ in 0..2 {
        s.mcp("add_comment", json!({"issue": "TRK-1", "body": "plain"}))
            .await;
    }
    assert_ne!(s.dump().await, before);
    assert_eq!(s.request_log_rows().await, 1);
}

#[tokio::test]
async fn mcp_and_rest_share_ids_per_user_but_never_confuse_requests() {
    let s = Server::start().await;
    let w = build_world(&s).await;
    let id = "cross-id-00001";
    let rest = s
        .call(
            "POST",
            "/api/v1/projects/TRK/issues",
            Some(&json!({"title": "Via REST", "type_id": w.task})),
            Some(id),
        )
        .await;
    assert_eq!(rest.status, 201);
    let mcp = s
        .mcp(
            "create_issue",
            json!({"project": "TRK", "title": "Via REST", "type_id": w.task, "request_id": id}),
        )
        .await;
    assert_eq!(
        mcp["isError"], true,
        "a different request under the same id"
    );
    assert!(tool_text(&mcp).contains(MISMATCH));
}
