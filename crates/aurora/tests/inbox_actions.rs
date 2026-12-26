//! The inbox's forms: each action changes the same state as its own page and
//! takes the item away, permissions stay those of the original action,
//! assignment and deferral show on the page, and the history lists what was
//! done. A repeat with the same request id applies once.

use std::net::SocketAddr;

use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::idea_planning::{self, Breakdown, Coverage, Size, Task};
use aurora_store::ideas::{self, NewIdea, NewRequirement, RequirementKind, Stage, StageMove};
use aurora_store::{Store, agents, inbox, issues, projects, workflows};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

const PASSWORD: &str = "Correct-Horse-Battery-9";
const FORM: (&str, &str) = ("Content-Type", "application/x-www-form-urlencoded");
const KEY: &str = "DEMO";
const HOUR: i64 = 3_600_000;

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

fn breakdown(requirement_id: i64) -> Breakdown {
    Breakdown {
        changes: Vec::new(),
        removals: Vec::new(),
        tasks: vec![Task {
            key: "one".into(),
            title: "Task one".into(),
            goal: "A goal".into(),
            done_when: "It works".into(),
            size: Size::Small,
            team: "owner".into(),
            depends_on: Vec::new(),
        }],
        coverage: vec![Coverage {
            requirement_id,
            tasks: vec!["one".into()],
        }],
    }
}

/// What the world holds: the firings of cards 4, 5 and 6, the question of
/// idea 1 and the proposals of ideas 2 and 3.
struct Made {
    firings: [i64; 3],
    question: i64,
    proposals: [i64; 2],
}

struct Server {
    addr: SocketAddr,
    store: Store,
    cookie: String,
    made: Made,
    stop: Option<oneshot::Sender<()>>,
    _dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.store.close_blocking();
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

impl Server {
    /// A running server with its owner signed in and project DEMO:
    ///
    /// - cards 1 and 2 wait for confirmation;
    /// - card 3's run ended needing a person;
    /// - cards 4 and 5 have a workflow link waiting, card 6 a limit marker;
    /// - idea 1 has one open question, ideas 2 and 3 a proposed breakdown.
    async fn start() -> Server {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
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
        let resp = send(
            addr,
            "POST",
            "/setup",
            &[FORM],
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
        let made = store.write(world).await.unwrap();
        Server {
            addr,
            store,
            cookie,
            made,
            stop: Some(stop),
            _dir: dir,
        }
    }

    async fn page(&self, path: &str) -> String {
        let resp = send(self.addr, "GET", path, &[("Cookie", &self.cookie)], "").await;
        assert_eq!(resp.status, 200, "{path}: {}", resp.body);
        resp.body
    }

    async fn post_as(&self, cookie: &str, path: &str, fields: &[(&str, &str)]) -> Resp {
        let headers = [("Cookie", cookie), ("Origin", "http://localhost"), FORM];
        send(self.addr, "POST", path, &headers, &encode(fields)).await
    }

    async fn post(&self, path: &str, fields: &[(&str, &str)]) -> Resp {
        self.post_as(&self.cookie.clone(), path, fields).await
    }

    /// An inline action on an item that must be accepted; the location.
    async fn act(&self, subject: &str, number: i64, action: &str, more: &[(&str, &str)]) -> String {
        let number = number.to_string();
        let mut fields = vec![
            ("project", KEY),
            ("subject", subject),
            ("number", number.as_str()),
            ("action", action),
        ];
        fields.extend_from_slice(more);
        let resp = self.post("/inbox/act", &fields).await;
        assert_eq!(resp.status, 303, "{action}: {}", resp.body);
        resp.header("location").unwrap().to_string()
    }

    async fn count(&self, sql: &'static str) -> i64 {
        self.store
            .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .await
            .unwrap()
    }

    async fn text(&self, sql: &'static str) -> String {
        self.store
            .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .await
            .unwrap()
    }

    /// Whether the card or idea is in the inbox now.
    async fn waits(&self, subject: &str, number: i64) -> bool {
        let subject = subject.to_string();
        self.store
            .read(move |c| {
                Ok(inbox::items(c, aurora_store::now_millis(), None, None)?
                    .iter()
                    .any(|i| i.subject.as_str() == subject && i.number == number))
            })
            .await
            .unwrap()
    }

    /// A signed-in person who is not the owner: the user id and the cookie.
    async fn member(&self, name: &'static str) -> (i64, String) {
        let (id, token) = self
            .store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO user (name, kind, role) VALUES (?1, 'human', 'member')",
                    [name],
                )?;
                let id = tx.last_insert_rowid();
                let session = aurora_store::auth::open_session(tx, aurora_store::now_millis(), id)?;
                Ok((id, session.token))
            })
            .await
            .unwrap();
        let (cookie_name, _) = self.cookie.split_once('=').unwrap();
        (id, format!("{cookie_name}={token}"))
    }
}

fn world(tx: &aurora_store::rusqlite::Transaction<'_>) -> Result<Made, aurora_store::StoreError> {
    let now = aurora_store::now_millis();
    let owner_id: i64 =
        tx.query_row("SELECT id FROM user WHERE role = 'owner'", [], |r| r.get(0))?;
    let owner = Principal {
        user_id: owner_id,
        role: Role::Owner,
        scope: Scope::Write,
    };
    let at = now - 6 * HOUR;
    projects::create_project(tx, at, &owner, KEY, "Demo board", None)?;
    projects::create_issue_type(tx, at, &owner, KEY, "Task")?;
    for n in 1..=6 {
        let new = serde_json::from_value(json!({"title": format!("card {n}")}))?;
        issues::create_issue(tx, at, &owner, KEY, new)?;
    }
    tx.execute(
        "INSERT INTO user (name, kind, role) VALUES ('bot', 'agent', 'agent')",
        [],
    )?;
    let bot = tx.last_insert_rowid();
    let agent = agents::create_agent(
        tx,
        at,
        &owner,
        agents::NewAgent {
            user_id: Some(bot),
            command: "agent".into(),
            projects: vec![KEY.into()],
            ..Default::default()
        },
    )?;
    let definition = json!({
        "name": "build",
        "budget": {"max_runs_per_day": 5},
        "nodes": [{"key": "build", "role": "Builder", "agent": "bot"}],
        "links": [{"key": "changed", "on": "issue.updated",
                   "action": {"kind": "start_node"}, "to": "build"}]
    });
    let workflow =
        workflows::create_workflow(tx, at, &owner, KEY, workflows::Draft { definition })?;

    let at = now - 5 * HOUR;
    tx.execute(
        "INSERT INTO issue_confirmation (issue_id, state, note, changed)
         SELECT id, 'ready', 'look at the page', ?1 FROM issue WHERE number IN (1, 2)",
        [at],
    )?;
    tx.execute(
        "INSERT INTO run (agent_id, issue_id, project_id, reason, status, boot_id, message,
                          created, queued_at, started, finished, duration_ms, outcome,
                          outcome_reason)
         SELECT ?1, id, project_id, 'manual', 'succeeded', 'boot', 'hi', ?2, ?2, ?2, ?2, 0,
                'needs_person', 'which colour?'
         FROM issue WHERE number = 3",
        [agent.id, at],
    )?;
    let mut firings = [0; 3];
    for (slot, (number, state, marker)) in [
        (4, "waiting", None),
        (5, "waiting", None),
        (6, "stopped_limit", Some("open")),
    ]
    .into_iter()
    .enumerate()
    {
        tx.execute(
            "INSERT INTO workflow_firing
                 (workflow_id, workflow_name, workflow_version, link_key, project_id,
                  issue_id, first_event_id, latest_event_id, created, due, column_id,
                  body_json, state, reason, decided, marker)
             SELECT ?1, 'build', 1, 'changed', i.project_id, i.id, 1, 1, ?3, ?3,
                    i.column_id, '{}', ?4,
                    CASE WHEN ?5 IS NULL THEN '' ELSE 'round limit of link \"changed\" reached (2)' END,
                    ?3, ?5
             FROM issue i WHERE i.number = ?2",
            aurora_store::rusqlite::params![workflow.id, number, at, state, marker],
        )?;
        firings[slot] = tx.last_insert_rowid();
    }

    let mut question = 0;
    let mut proposals = [0; 2];
    for (n, title) in ["Export", "Import", "Sync"].into_iter().enumerate() {
        let idea = ideas::create_idea(
            tx,
            at,
            &owner,
            KEY,
            NewIdea {
                title: title.into(),
                body: None,
            },
        )?;
        let number = idea.idea.number;
        let must = ideas::add_requirement(
            tx,
            at,
            &owner,
            KEY,
            number,
            NewRequirement {
                text: "Does the thing".into(),
                kind: RequirementKind::Must,
                status: None,
            },
        )?;
        let wanted = StageMove {
            stage: Stage::Approved,
            version: None,
        };
        ideas::move_stage(tx, at, &owner, KEY, number, wanted)?;
        let version = ideas::get_idea(tx, KEY, number)?.idea.version;
        if n == 0 {
            let asked = idea_planning::ask(
                tx,
                at,
                &owner,
                KEY,
                number,
                version,
                &["Which format?".to_string()],
            )?;
            question = asked
                .requirements
                .iter()
                .find(|r| r.kind == RequirementKind::Question)
                .map(|r| r.id)
                .unwrap_or_default();
        } else {
            let proposal =
                idea_planning::propose(tx, at, &owner, KEY, number, version, breakdown(must.id))?;
            proposals[n - 1] = proposal.id;
        }
    }
    Ok(Made {
        firings,
        question,
        proposals,
    })
}

#[tokio::test]
async fn the_page_offers_the_actions_of_each_kind() {
    let s = Server::start().await;
    let body = s.page("/inbox").await;
    for action in [
        "confirm",
        "send_back",
        "answer",
        "confirm_link",
        "reject_link",
        "dismiss",
        "answer_question",
        "accept",
        "refuse",
    ] {
        assert!(
            body.contains(&format!("name=\"action\" value=\"{action}\"")),
            "no {action} form"
        );
    }
    assert!(body.contains("action=\"/inbox/assign\""));
    assert!(body.contains("action=\"/inbox/defer\""));
    assert!(body.contains("Which format?"), "the open question is shown");
    // No history yet.
    assert!(!body.contains("Recently done from the inbox"));
}

#[tokio::test]
async fn a_failed_run_is_dismissed_from_the_inbox() {
    let s = Server::start().await;
    let run = s
        .store
        .write(|tx| {
            let now = aurora_store::now_millis();
            tx.execute(
                "INSERT INTO run (agent_id, issue_id, project_id, reason, status, boot_id,
                                  message, created, queued_at, started, finished, duration_ms,
                                  error, outcome)
                 SELECT a.id, i.id, i.project_id, 'manual', 'failed', 'boot', 'hi', ?1, ?1, ?1,
                        ?1, 0, 'it broke', 'failed'
                 FROM issue i, agent a WHERE i.number = 1",
                [now],
            )?;
            Ok(tx.last_insert_rowid())
        })
        .await
        .unwrap()
        .to_string();
    let body = s.page("/inbox").await;
    assert!(body.contains("name=\"action\" value=\"dismiss_run\""));
    assert!(body.contains("the run of bot failed"));

    let to = s.act("card", 1, "dismiss_run", &[("run", &run)]).await;
    assert_eq!(to, "/inbox?done=run_dismissed");
    assert!(!s.page("/inbox").await.contains("the run of bot failed"));
    assert!(s.page(&to).await.contains("dismissed a failed run on"));
    assert_eq!(
        s.count("SELECT COUNT(*) FROM event WHERE kind = 'run.dismissed'")
            .await,
        1
    );
}

#[tokio::test]
async fn confirm_and_send_back_change_the_card_as_its_own_page_does() {
    let s = Server::start().await;
    let to = s.act("card", 1, "confirm", &[]).await;
    assert_eq!(to, "/inbox?done=confirmed");
    assert!(!s.waits("card", 1).await);
    assert_eq!(
        s.text(
            "SELECT c.state FROM issue_confirmation c JOIN issue i ON i.id = c.issue_id
             WHERE i.number = 1"
        )
        .await,
        "confirmed"
    );
    assert_eq!(
        s.text(
            "SELECT c.state_type FROM issue i JOIN \"column\" c ON c.id = i.column_id
             WHERE i.number = 1"
        )
        .await,
        "completed"
    );
    assert_eq!(
        s.count("SELECT COUNT(*) FROM event WHERE kind = 'issue.confirmed'")
            .await,
        1
    );

    // Send back needs a reason.
    let refused = s
        .post(
            "/inbox/act",
            &[
                ("project", KEY),
                ("subject", "card"),
                ("number", "2"),
                ("action", "send_back"),
                ("text", "  "),
            ],
        )
        .await;
    assert_eq!(refused.status, 422);
    assert!(refused.body.contains("write a few words first"));
    assert!(s.waits("card", 2).await);

    s.act(
        "card",
        2,
        "send_back",
        &[("text", "The border is missing.")],
    )
    .await;
    assert!(!s.waits("card", 2).await);
    assert_eq!(
        s.text(
            "SELECT c.state FROM issue_confirmation c JOIN issue i ON i.id = c.issue_id
             WHERE i.number = 2"
        )
        .await,
        "required"
    );
    assert_eq!(
        s.count(
            "SELECT COUNT(*) FROM comment m JOIN issue i ON i.id = m.issue_id
             WHERE i.number = 2 AND m.body = 'The border is missing.'"
        )
        .await,
        1
    );
    let body = s.page("/inbox?done=sent_back").await;
    assert!(body.contains("Sent back: your reason is on the card."));
    assert!(body.contains("Recently done from the inbox"));
    assert!(body.contains("owner sent back"));
    assert!(body.contains("owner confirmed"));
}

#[tokio::test]
async fn an_answer_is_a_comment_on_the_card_and_settles_the_run() {
    let s = Server::start().await;
    s.act("card", 3, "answer", &[("text", "Blue, please.")])
        .await;
    assert!(!s.waits("card", 3).await);
    assert_eq!(
        s.count(
            "SELECT COUNT(*) FROM comment m JOIN issue i ON i.id = m.issue_id
             WHERE i.number = 3 AND m.body = 'Blue, please.'"
        )
        .await,
        1
    );
    assert_eq!(
        s.text("SELECT detail FROM inbox_history WHERE action = 'answered'")
            .await,
        "Blue, please."
    );
}

#[tokio::test]
async fn workflow_links_and_markers_are_settled_by_their_firing() {
    let s = Server::start().await;
    let [link, rejected, marker] = s.made.firings.map(|id| id.to_string());

    // A firing of another card is not this item's.
    let wrong = s
        .post(
            "/inbox/act",
            &[
                ("project", KEY),
                ("subject", "card"),
                ("number", "5"),
                ("action", "confirm_link"),
                ("firing", &link),
            ],
        )
        .await;
    assert_eq!(wrong.status, 409, "{}", wrong.body);
    assert!(s.waits("card", 4).await);
    assert_eq!(s.count("SELECT COUNT(*) FROM inbox_history").await, 0);

    s.act("card", 4, "confirm_link", &[("firing", &link)]).await;
    s.act("card", 5, "reject_link", &[("firing", &rejected)])
        .await;
    s.act("card", 6, "dismiss", &[("firing", &marker)]).await;
    for n in 4..=6 {
        assert!(!s.waits("card", n).await, "card {n} still waits");
    }
    assert_eq!(
        s.count("SELECT COUNT(*) FROM workflow_firing WHERE state = 'waiting' OR marker = 'open'")
            .await,
        0
    );
    assert_eq!(s.count("SELECT COUNT(*) FROM inbox_history").await, 3);
}

#[tokio::test]
async fn idea_questions_and_breakdowns_are_decided_as_on_the_idea_page() {
    let s = Server::start().await;
    let question = s.made.question.to_string();
    let [accepted, refused] = s.made.proposals.map(|id| id.to_string());

    s.act(
        "idea",
        1,
        "answer_question",
        &[("question", &question), ("text", "CSV")],
    )
    .await;
    assert!(!s.waits("idea", 1).await);
    assert!(
        s.text("SELECT text FROM idea_requirement WHERE kind = 'question'")
            .await
            .ends_with("Answer: CSV")
    );

    // A member who may not approve is refused, as on the idea page.
    let (_, member) = s.member("pat").await;
    let denied = s
        .post_as(
            &member,
            "/inbox/act",
            &[
                ("project", KEY),
                ("subject", "idea"),
                ("number", "2"),
                ("action", "accept"),
                ("proposal", &accepted),
            ],
        )
        .await;
    assert_eq!(denied.status, 403, "{}", denied.body);
    assert!(s.waits("idea", 2).await);
    assert_eq!(
        s.count("SELECT COUNT(*) FROM inbox_history WHERE action = 'breakdown_accepted'")
            .await,
        0
    );
    let member_page = send(s.addr, "GET", "/inbox", &[("Cookie", &member)], "").await;
    assert!(
        member_page
            .body
            .contains("Only the owner or an approver of this project")
    );

    s.act("idea", 2, "accept", &[("proposal", &accepted)]).await;
    assert!(!s.waits("idea", 2).await);
    assert_eq!(
        s.count("SELECT COUNT(*) FROM idea_proposal WHERE accepted IS NOT NULL")
            .await,
        1
    );
    s.act(
        "idea",
        3,
        "refuse",
        &[("proposal", &refused), ("text", "Too small.")],
    )
    .await;
    assert!(!s.waits("idea", 3).await);
}

#[tokio::test]
async fn a_repeat_applies_once_and_a_settled_item_says_so() {
    let s = Server::start().await;
    let fields = [
        ("project", KEY),
        ("subject", "card"),
        ("number", "1"),
        ("action", "confirm"),
        ("request_id", "inbox-confirm-1"),
        ("filter_project", KEY),
        ("filter_kind", "confirmation"),
    ];
    for _ in 0..2 {
        let resp = s.post("/inbox/act", &fields).await;
        assert_eq!(resp.status, 303, "{}", resp.body);
        assert_eq!(
            resp.header("location"),
            Some("/inbox?done=confirmed&project=DEMO&kind=confirmation")
        );
    }
    assert_eq!(
        s.count("SELECT COUNT(*) FROM event WHERE kind = 'issue.confirmed'")
            .await,
        1
    );
    assert_eq!(s.count("SELECT COUNT(*) FROM inbox_history").await, 1);

    // A new request about the settled item.
    let stale = s.post("/inbox/act", &fields[..4]).await;
    assert_eq!(stale.status, 409);
    assert!(
        stale
            .body
            .contains("nothing about DEMO-1 waits for a person any more")
    );
    assert_eq!(s.count("SELECT COUNT(*) FROM inbox_history").await, 1);
}

#[tokio::test]
async fn an_item_is_assigned_and_put_aside_with_a_history() {
    let s = Server::start().await;
    let (pat, _) = s.member("pat").await;
    let pat = pat.to_string();
    let item = [("project", KEY), ("subject", "card"), ("number", "1")];
    let with = |more: &[(&'static str, &str)]| {
        let mut fields: Vec<(&str, String)> =
            item.iter().map(|(k, v)| (*k, v.to_string())).collect();
        fields.extend(more.iter().map(|(k, v)| (*k, v.to_string())));
        fields
    };
    let post = |fields: Vec<(&'static str, String)>, path: &'static str| {
        let s = &s;
        async move {
            let fields: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
            s.post(path, &fields).await
        }
    };

    let resp = post(with(&[("assignee", &pat)]), "/inbox/assign").await;
    assert_eq!(resp.header("location"), Some("/inbox?done=assigned"));
    let body = s.page("/inbox").await;
    assert!(body.contains("Assigned to pat"));
    assert!(body.contains("owner assigned"));
    assert_eq!(
        s.count("SELECT COUNT(*) FROM event WHERE kind = 'inbox.assigned'")
            .await,
        1
    );

    let waiting = || {
        s.store
            .read(|c| inbox::count(c, aurora_store::now_millis(), None))
    };
    let before = waiting().await.unwrap();
    let bad = post(with(&[("until", "someday")]), "/inbox/defer").await;
    assert_eq!(bad.status, 422);
    assert!(bad.body.contains("YYYY-MM-DD"));
    let resp = post(with(&[("until", "2099-01-01")]), "/inbox/defer").await;
    assert_eq!(resp.header("location"), Some("/inbox?done=deferred"));
    assert_eq!(waiting().await.unwrap(), before - 1);
    let body = s.page("/inbox").await;
    assert!(body.contains("Put aside (1)"));
    assert!(body.contains("Put aside until 2099-01-01"));
    assert!(body.contains("Bring back now"));
    assert!(body.contains("owner put aside"));

    let resp = post(with(&[("until", "")]), "/inbox/defer").await;
    assert_eq!(resp.header("location"), Some("/inbox?done=undeferred"));
    assert_eq!(waiting().await.unwrap(), before);
    let resp = post(with(&[("assignee", "")]), "/inbox/assign").await;
    assert_eq!(resp.header("location"), Some("/inbox?done=unassigned"));
    let body = s.page("/inbox").await;
    assert!(!body.contains("Assigned to pat"));
    assert!(!body.contains("Put aside ("));
    assert_eq!(
        s.count("SELECT COUNT(*) FROM inbox_history").await,
        4,
        "assigned, deferred, undeferred, unassigned"
    );
}
