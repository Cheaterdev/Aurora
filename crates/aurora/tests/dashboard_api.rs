//! The dashboard: `GET /api/v1/dashboard`, the `/dashboard` page, its live
//! fragment and the event stream that tells it to refresh, with the
//! `fake_agent` example standing in for real agents.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use aurora::runner::{RunnerConfig, RunnerOptions};
use aurora_store::Store;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::common;

const LONG: &str = "20";

fn fake_agent() -> PathBuf {
    let bin = PathBuf::from(common::harness::BIN);
    let name = format!("fake_agent{}", std::env::consts::EXE_SUFFIX);
    let path = bin.parent().expect("a folder").join("examples").join(name);
    assert!(
        path.exists(),
        "build the examples first: {}",
        path.display()
    );
    path
}

struct Reply {
    status: u16,
    head: String,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(self.body.trim())
            .unwrap_or_else(|_| panic!("not JSON: {} {}", self.status, self.body))
    }
}

struct Server {
    addr: std::net::SocketAddr,
    owner: String,
    db: PathBuf,
    _dir: tempfile::TempDir,
    stop: Option<oneshot::Sender<()>>,
    done: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

impl Server {
    async fn start(max_runs: i64) -> Server {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.db");
        let store = Store::open(&db).unwrap();
        let owner = common::owner_key(&store).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let options = RunnerOptions {
            poll_every: Duration::from_millis(50),
            schedule_every: Duration::from_millis(100),
            max_runs,
            ..RunnerOptions::default()
        };
        let config = RunnerConfig::for_server(&store, addr, options);
        let runner = aurora::Runner::start(store.clone(), config).await.unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let done = tokio::spawn(aurora::serve_with(
            listener,
            store,
            async {
                let _ = stopped.await;
            },
            aurora::ShutdownHooks::new(),
            Some(runner),
        ));
        Server {
            addr,
            owner,
            db,
            _dir: dir,
            stop: Some(stop),
            done: Some(done),
        }
    }

    async fn shutdown(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(done) = self.done.take() {
            tokio::time::timeout(Duration::from_secs(30), done)
                .await
                .expect("shutdown must not hang")
                .unwrap()
                .unwrap();
        }
    }

    async fn raw(&self, method: &str, path: &str, key: Option<&str>, extra: &str) -> Reply {
        let auth = key.map_or(String::new(), |k| format!("Authorization: Bearer {k}\r\n"));
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{auth}{extra}\
             Content-Type: application/json\r\nContent-Length: 0\r\n\r\n"
        );
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut text = String::new();
        stream.read_to_string(&mut text).await.unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        Reply {
            status: head.split(' ').nth(1).unwrap().parse().unwrap(),
            head: head.to_ascii_lowercase(),
            body: body.to_string(),
        }
    }

    async fn send_json(&self, method: &str, path: &str, body: Value) -> Value {
        let body = body.to_string();
        let request = format!(
            "{method} /api/v1{path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Authorization: Bearer {}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n{body}",
            self.owner,
            body.len()
        );
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut text = String::new();
        stream.read_to_string(&mut text).await.unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status: u16 = head.split(' ').nth(1).unwrap().parse().unwrap();
        assert!((200..300).contains(&status), "{method} {path}: {text}");
        serde_json::from_str(body.trim()).unwrap_or(Value::Null)
    }

    async fn dashboard(&self) -> Value {
        let reply = self
            .raw("GET", "/api/v1/dashboard", Some(&self.owner), "")
            .await;
        assert_eq!(reply.status, 200, "{}", reply.body);
        reply.json()
    }

    async fn page(&self, path: &str) -> Reply {
        self.raw(
            "GET",
            path,
            Some(&self.owner),
            "X-Requested-With: aurora\r\n",
        )
        .await
    }

    async fn project(&self, key: &str, issues: &[&str]) {
        self.send_json(
            "POST",
            "/projects",
            json!({"key": key, "name": format!("Project {key}")}),
        )
        .await;
        self.send_json(
            "POST",
            &format!("/projects/{key}/issue-types"),
            json!({"name": "Task"}),
        )
        .await;
        for title in issues {
            self.send_json(
                "POST",
                &format!("/projects/{key}/issues"),
                json!({"title": title}),
            )
            .await;
        }
    }

    /// Registers an agent; returns (user id, key).
    async fn agent(&self, name: &str, args: &[&str], projects: &[&str]) -> (i64, String) {
        let made = self
            .send_json(
                "POST",
                "/agents",
                json!({
                    "name": name,
                    "command": fake_agent().display().to_string(),
                    "args": args,
                    "projects": projects,
                    "max_concurrent": 3,
                    "create_key": true
                }),
            )
            .await;
        (
            made["agent"]["user_id"].as_i64().unwrap(),
            made["key"].as_str().unwrap().to_string(),
        )
    }

    async fn assign(&self, project: &str, number: i64, user: i64) {
        self.send_json(
            "PATCH",
            &format!("/projects/{project}/issues/{number}"),
            json!({"assignee_id": user}),
        )
        .await;
    }

    /// Polls the dashboard until `ready` holds.
    async fn until(&self, what: &str, ready: impl Fn(&Value) -> bool) -> Value {
        let started = Instant::now();
        loop {
            let data = self.dashboard().await;
            if ready(&data) {
                return data;
            }
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "never: {what}: {data}"
            );
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    async fn cancel(&self, run: i64) {
        self.send_json("POST", &format!("/runs/{run}/cancel"), Value::Null)
            .await;
    }
}

fn len(data: &Value, field: &str) -> usize {
    data[field].as_array().unwrap().len()
}

#[tokio::test]
async fn an_idea_goes_from_the_board_to_an_approved_plan() {
    let mut server = Server::start(2).await;
    server.project("AA", &[]).await;
    let empty = server.page("/dashboard").await.body;
    for text in [
        "Needs nothing",
        "0 open ideas",
        "No cycle is open",
        "nothing waits for you",
        "New idea",
        "id=\"new-idea\"",
    ] {
        assert!(empty.contains(text), "missing {text:?}: {empty}");
    }

    let idea = server
        .send_json(
            "POST",
            "/projects/AA/idea-cards",
            json!({"title": "Saved baskets"}),
        )
        .await;
    assert_eq!(idea["number"], 1);
    let listed = server.page("/p/AA/board").await.body;
    for text in [
        "data-idea=\"1\"",
        "Saved baskets",
        "Not planned yet",
        "data-action=\"start-planning\"",
        "Tasks without an idea",
    ] {
        assert!(listed.contains(text), "missing {text:?}: {listed}");
    }
    let card = server.page("/p/AA/1").await.body;
    for text in [
        "data-section=\"tree\"",
        "No tasks yet",
        "Start planning",
        "Nothing under an idea can be started",
    ] {
        assert!(card.contains(text), "missing {text:?}: {card}");
    }

    server
        .send_json(
            "POST",
            "/projects/AA/issues",
            json!({"title": "Keep the basket", "parent": 1}),
        )
        .await;
    let card = server.page("/p/AA/1").await.body;
    for text in ["Keep the basket", "Proposed", "Approve the plan"] {
        assert!(card.contains(text), "missing {text:?}: {card}");
    }
    let listed = server.page("/p/AA/board").await.body;
    assert!(listed.contains("Review the plan"), "{listed}");
    assert!(listed.contains("1 idea, 1 needs you"), "{listed}");
    // The inbox does not list plans; the dashboard does.
    let needs = server.page("/dashboard/live").await.body;
    for text in [
        "The plan is ready: 1 task",
        "1 needs you",
        "in 1 of 1 project",
        "href=\"/p/AA#card-1/tree\"",
    ] {
        assert!(needs.contains(text), "missing {text:?}: {needs}");
    }

    let (_, after) = card
        .split_once("data-action=\"approve-plan\" data-shown=\"")
        .unwrap();
    let shown = after.split('"').next().unwrap();
    server
        .send_json(
            "POST",
            "/projects/AA/issues/1/approve",
            json!({"plan": shown}),
        )
        .await;
    let listed = server.page("/p/AA/board").await.body;
    for text in [
        "Approved, not started yet",
        "Build \u{b7} 0 of 1",
        "data-card=\"1\" data-part=\"tree\"",
    ] {
        assert!(listed.contains(text), "missing {text:?}: {listed}");
    }
    let needs = server.page("/dashboard/live").await.body;
    assert!(!needs.contains("The plan is ready"), "{needs}");
    assert!(needs.contains("1 open idea"), "{needs}");
    // Approved work starts by itself, so no cycle is asked for.
    assert!(!listed.contains("Add to a cycle"), "{listed}");
    let card = server.page("/p/AA/1").await.body;
    assert!(!card.contains("Approve the plan"), "{card}");
    assert!(card.contains("Not started"), "{card}");
    server.shutdown().await;
}

#[tokio::test]
async fn an_empty_database_answers_with_empty_sections_and_zero_buckets() {
    let mut server = Server::start(2).await;
    let data = server.dashboard().await;
    assert_eq!(len(&data, "active"), 0);
    assert_eq!(len(&data, "queued"), 0);
    assert_eq!(data["queued_total"], 0);
    assert_eq!(len(&data, "recent"), 0);
    assert_eq!(data["cost_today"]["total"]["runs"], 0);
    assert_eq!(len(&data["cost_today"], "by_agent"), 0);
    assert_eq!(len(&data["throughput"], "hourly"), 24);
    assert_eq!(len(&data["throughput"], "daily"), 14);
    assert!(
        data["throughput"]["hourly"]
            .as_array()
            .unwrap()
            .iter()
            .all(|b| b["finished"] == 0)
    );

    // The page says plainly what each section shows when there is nothing.
    let page = server.page("/dashboard").await;
    assert_eq!(page.status, 200, "{}", page.body);
    for text in [
        "Needs you",
        "Working now",
        "no team busy",
        "There is no project yet.",
        "No run has ended today",
        "No run ended in the last 24 hours.",
        "No run ended in the last 14 days.",
        "href=\"/dashboard\"",
    ] {
        assert!(page.body.contains(text), "missing {text:?}: {}", page.body);
    }
    assert!(page.head.contains("no-store"));
    server.shutdown().await;
}

#[tokio::test]
async fn active_queued_and_finished_runs_show_up_and_move_between_sections() {
    let mut server = Server::start(1).await;
    server
        .project("AA", &["Fix the thing", "Then this thing"])
        .await;
    let (user, _) = server.agent("bot", &["--sleep", LONG], &["AA"]).await;
    server.assign("AA", 1, user).await;
    let data = server
        .until("first run active", |d| len(d, "active") == 1)
        .await;
    server.assign("AA", 2, user).await;
    let data2 = server
        .until("second run queued", |d| len(d, "queued") == 1)
        .await;

    let active = &data["active"][0];
    assert_eq!(active["issue"], "AA-1");
    assert_eq!(active["title"], "Fix the thing");
    assert_eq!(active["agent"], "bot");
    assert!(active["since"].as_i64().unwrap() > 0);
    let queued = &data2["queued"][0];
    assert_eq!(
        (queued["issue"].clone(), queued["position"].clone()),
        (json!("AA-2"), json!(1))
    );
    assert_eq!(queued["title"], "Then this thing");
    assert_eq!(data2["queued_total"], 1);

    // The page counts both; the list of runs names them.
    let page = server.page("/dashboard/live").await;
    assert_eq!(page.status, 200);
    assert!(
        page.body.starts_with("<div"),
        "a fragment, not a page: {}",
        page.body
    );
    for text in ["1 team busy", "1 run waits for a slot", "1 task at work"] {
        assert!(page.body.contains(text), "missing {text:?}: {}", page.body);
    }
    let runs = server.page("/runs").await.body;
    for text in [
        "Fix the thing",
        "Then this thing",
        "Waits for a free slot",
        "href=\"/p/AA/1\"",
    ] {
        assert!(runs.contains(text), "missing {text:?}: {runs}");
    }

    // Cancel the running one: it becomes a recent run, and the queued one starts.
    let first = active["run_id"].as_i64().unwrap();
    server.cancel(first).await;
    let after = server
        .until("canceled run listed and queue drained", |d| {
            len(d, "recent") >= 1 && len(d, "queued") == 0 && len(d, "active") == 1
        })
        .await;
    assert_eq!(after["recent"][0]["run_id"], first);
    assert_eq!(after["recent"][0]["outcome"], "canceled");
    assert_eq!(after["active"][0]["issue"], "AA-2");
    assert_eq!(after["throughput"]["hourly"][23]["finished"], 1);
    assert_eq!(after["throughput"]["daily"][13]["finished"], 1);

    server
        .cancel(after["active"][0]["run_id"].as_i64().unwrap())
        .await;
    server.shutdown().await;
    let report = aurora_store::invariants::check_file(Path::new(&server.db)).unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
}

#[tokio::test]
async fn cost_today_sums_reported_costs_and_says_not_reported_for_the_rest() {
    let mut server = Server::start(4).await;
    server.project("AA", &["one", "two"]).await;
    let (reporting, _) = server
        .agent("reporter", &["--report", "100,40,0.25"], &["AA"])
        .await;
    let (silent, _) = server.agent("silent", &[], &["AA"]).await;
    server.assign("AA", 1, reporting).await;
    server.assign("AA", 2, silent).await;
    let data = server.until("both ended", |d| len(d, "recent") == 2).await;

    let today = &data["cost_today"];
    assert_eq!(today["total"]["runs"], 2);
    assert_eq!(today["total"]["runs_with_cost"], 1);
    assert_eq!(today["total"]["cost_micros"], 250_000);
    let agents = today["by_agent"].as_array().unwrap();
    let by_name = |name: &str| agents.iter().find(|a| a["name"] == name).unwrap();
    assert_eq!(by_name("reporter")["cost_micros"], 250_000);
    assert_eq!(by_name("reporter")["runs_with_cost"], 1);
    assert_eq!(by_name("silent")["runs_with_cost"], 0);
    let recent = data["recent"].as_array().unwrap();
    let cost_of =
        |issue: &str| recent.iter().find(|r| r["issue"] == issue).unwrap()["cost_micros"].clone();
    assert_eq!(cost_of("AA-1"), 250_000);
    assert_eq!(cost_of("AA-2"), Value::Null, "not reported is null, not 0");
    assert!(recent.iter().all(|r| r["outcome"] == "finished"));

    let page = server.page("/dashboard").await;
    assert!(page.body.contains("$0.2500"), "{}", page.body);
    let teams = server.page("/settings/teams").await.body;
    assert!(teams.contains("cost not reported"), "{teams}");
    assert!(teams.contains("Last 7 days:"), "{teams}");
    assert!(
        page.body.contains("1 of 2 runs reported a cost"),
        "{}",
        page.body
    );
    assert!(
        page.body.contains(r#"<svg class="dash-chart""#),
        "the throughput bars are inline SVG"
    );
    assert!(!page.body.contains("<script>"), "no inline script");
    server.shutdown().await;
}

/// The markup of one card on the board, from its opening tag to the next card.
fn board_card<'a>(board: &'a str, ident: &str) -> &'a str {
    board
        .split("<li class=\"card")
        .skip(1)
        .find(|chunk| chunk.contains(&format!(">{ident}</span>")))
        .unwrap_or_else(|| panic!("no card for {ident}: {board}"))
}

#[tokio::test]
async fn a_board_card_with_a_running_run_shows_who_works_on_it_until_the_run_ends() {
    let mut server = Server::start(1).await;
    server.project("AA", &["Fix the thing", "Another"]).await;
    server
        .send_json(
            "PATCH",
            "/projects/AA/issues/2",
            json!({"priority": "urgent"}),
        )
        .await;
    let (user, _) = server.agent("bot", &["--sleep", LONG], &["AA"]).await;
    server.assign("AA", 1, user).await;

    let started = Instant::now();
    let board = loop {
        let board = server.page("/p/AA/board").await.body;
        if board.contains("is working") {
            break board;
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "never running: {board}"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    };
    let run = server.dashboard().await["active"][0]["run_id"]
        .as_i64()
        .unwrap();

    let busy = board_card(&board, "AA-1");
    assert!(busy.starts_with(" running\""), "{busy}");
    for text in [
        "bot is working".to_string(),
        format!("href=\"/p/AA/runs/{run}\""),
        "class=\"elapsed\" data-since=".to_string(),
        "class=\"team-chip\"".to_string(),
        "title=\"bot (agent team)\"".to_string(),
    ] {
        assert!(busy.contains(&text), "missing {text:?}: {busy}");
    }
    let idle = board_card(&board, "AA-2");
    assert!(!idle.starts_with(" running"), "{idle}");
    assert!(!idle.contains("is working"), "{idle}");
    assert!(!idle.contains("class=\"team-chip\""), "{idle}");
    assert!(
        idle.contains("class=\"prio\" data-priority=\"urgent\"")
            && idle.contains("Priority: urgent"),
        "{idle}"
    );
    // The clock on the board counts from the server's time.
    assert!(board.contains("data-now=\""), "{board}");
    // Every column has the icon of its state type, with the state in words too.
    for state in ["backlog", "unstarted", "started", "completed", "canceled"] {
        let icon = format!("<svg class=\"state-icon\" data-state=\"{state}\"");
        assert!(board.contains(&icon), "no icon for {state}: {board}");
        assert!(board.contains(&format!("State: {state}")), "{board}");
    }
    assert!(!board.contains("style=\""), "no inline style: {board}");
    // Without a positioned board, the hidden text of the columns scrolled out of
    // view widens the page.
    let css = include_str!("../assets/app.css").replace('\r', "");
    let rule = css.split("\n.board {").nth(1).expect("a board rule");
    let rule = rule.split('}').next().unwrap();
    assert!(rule.contains("position: relative;"), "{rule}");

    server.cancel(run).await;
    server
        .until("the run ended", |d| len(d, "active") == 0)
        .await;
    let board = server.page("/p/AA/board").await.body;
    assert!(!board.contains("is working"), "{board}");
    assert!(!board_card(&board, "AA-1").starts_with(" running"));
    server.shutdown().await;
}

/// Reads the event stream until `needle` appears or the time is up.
async fn read_stream_until(stream: &mut TcpStream, seen: &mut String, needle: &str) -> bool {
    let started = Instant::now();
    let mut buffer = [0_u8; 4096];
    while started.elapsed() < Duration::from_secs(20) {
        if seen.contains(needle) {
            return true;
        }
        match tokio::time::timeout(Duration::from_millis(500), stream.read(&mut buffer)).await {
            Ok(Ok(0)) | Ok(Err(_)) => return seen.contains(needle),
            Ok(Ok(n)) => seen.push_str(&String::from_utf8_lossy(&buffer[..n])),
            Err(_) => {}
        }
    }
    seen.contains(needle)
}

#[tokio::test]
async fn the_event_stream_reports_a_changed_run_and_the_fragment_then_shows_it() {
    let mut server = Server::start(2).await;
    server.project("AA", &["Watch me"]).await;
    let (user, _) = server.agent("bot", &["--sleep", LONG], &["AA"]).await;

    // The stream the page opens: no project filter.
    let mut stream = TcpStream::connect(server.addr).await.unwrap();
    let request = format!(
        "GET /events/stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\n\
         Accept: text/event-stream\r\n\r\n",
        server.owner
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut seen = String::new();
    assert!(
        read_stream_until(&mut stream, &mut seen, "200").await,
        "{seen}"
    );

    assert!(
        !server
            .page("/dashboard/live")
            .await
            .body
            .contains("1 task at work")
    );
    server.assign("AA", 1, user).await;
    assert!(
        read_stream_until(&mut stream, &mut seen, "\"entity_kind\":\"run\"").await,
        "no run event on the stream: {seen}"
    );
    let started = Instant::now();
    loop {
        let fragment = server.page("/dashboard/live").await;
        if fragment.body.contains("1 task at work") {
            assert!(fragment.body.contains("id=\"dashboard\""));
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{}",
            fragment.body
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    drop(stream);
    let run = server.dashboard().await["active"][0]["run_id"]
        .as_i64()
        .unwrap();
    server.cancel(run).await;
    server.shutdown().await;
}

#[tokio::test]
async fn people_need_to_sign_in_and_an_agent_key_sees_only_its_projects() {
    let mut server = Server::start(4).await;
    server.project("AA", &["mine"]).await;
    server.project("BB", &["theirs"]).await;
    let (mine, my_key) = server.agent("mine-bot", &["--sleep", LONG], &["AA"]).await;
    let (theirs, _) = server.agent("their-bot", &["--sleep", LONG], &["BB"]).await;
    server.assign("AA", 1, mine).await;
    server.assign("BB", 1, theirs).await;
    let all = server.until("both active", |d| len(d, "active") == 2).await;

    // Not signed in: the API says 401, the page sends a person to sign in.
    let anonymous = server.raw("GET", "/api/v1/dashboard", None, "").await;
    assert_eq!(anonymous.status, 401);
    let redirect = server.raw("GET", "/dashboard", None, "").await;
    assert!(
        (300..400).contains(&redirect.status) && redirect.head.contains("/sign-in"),
        "{} {}",
        redirect.status,
        redirect.head
    );

    // An agent's key: the data of its allowed projects only; never the page.
    let seen = server
        .raw("GET", "/api/v1/dashboard", Some(&my_key), "")
        .await;
    assert_eq!(seen.status, 200, "{}", seen.body);
    let seen = seen.json();
    assert_eq!(len(&seen, "active"), 1);
    assert_eq!(seen["active"][0]["issue"], "AA-1");
    assert!(!seen.to_string().contains("BB-1") && !seen.to_string().contains("theirs"));
    let page = server
        .raw(
            "GET",
            "/dashboard",
            Some(&my_key),
            "X-Requested-With: aurora\r\n",
        )
        .await;
    assert_eq!(page.status, 403);
    let live = server
        .raw(
            "GET",
            "/dashboard/live",
            Some(&my_key),
            "X-Requested-With: aurora\r\n",
        )
        .await;
    assert_eq!(live.status, 403);

    // The owner sees both.
    assert_eq!(len(&all, "active"), 2);
    for run in all["active"].as_array().unwrap() {
        server.cancel(run["run_id"].as_i64().unwrap()).await;
    }
    server.shutdown().await;
}

impl Server {
    /// Sends a form as a page does; answers with the status and the address
    /// it leads to.
    async fn form(&self, path: &str, body: &str) -> (u16, String) {
        // The pages take a form from a signed-in person only, not with a key.
        let session = {
            let mut db = aurora_store::rusqlite::Connection::open(&self.db).unwrap();
            let tx = db.transaction().unwrap();
            let now = aurora_store::now_millis();
            let session = aurora_store::auth::open_session(&tx, now, 1).unwrap();
            tx.commit().unwrap();
            session.token
        };
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Cookie: aurora_session={session}\r\nOrigin: http://localhost\r\n\
             Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut text = String::new();
        stream.read_to_string(&mut text).await.unwrap();
        let head = text.split("\r\n\r\n").next().unwrap();
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        let to = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(": ")?;
                name.eq_ignore_ascii_case("location").then_some(value)
            })
            .unwrap_or_default();
        (status, to.to_string())
    }

    async fn column(&self, project: &str, state: &str) -> i64 {
        let reply = self
            .raw(
                "GET",
                &format!("/api/v1/projects/{project}/columns"),
                Some(&self.owner),
                "",
            )
            .await;
        let columns = reply.json();
        let columns = columns.as_array().cloned().unwrap_or_default();
        let found = columns.iter().find(|c| c["state_type"] == state);
        found.unwrap_or_else(|| panic!("no {state} column: {columns:?}"))["id"]
            .as_i64()
            .unwrap()
    }

    async fn card(&self, project: &str, body: Value) -> i64 {
        self.send_json("POST", &format!("/projects/{project}/issues"), body)
            .await["number"]
            .as_i64()
            .unwrap()
    }

    /// An approved idea with this many tasks; answers with its number.
    async fn plan(&self, project: &str, title: &str, tasks: usize) -> i64 {
        let made = self
            .send_json(
                "POST",
                &format!("/projects/{project}/idea-cards"),
                json!({ "title": title }),
            )
            .await;
        let idea = made["number"].as_i64().unwrap();
        for n in 1..=tasks {
            self.card(
                project,
                json!({"title": format!("{title} part {n}"), "parent": idea}),
            )
            .await;
        }
        let column = self.column(project, "backlog").await;
        for number in idea..=idea + i64::try_from(tasks).unwrap() {
            self.send_json(
                "POST",
                &format!("/projects/{project}/issues/{number}/move"),
                json!({ "column_id": column }),
            )
            .await;
        }
        idea
    }
}

#[tokio::test]
async fn the_board_draws_the_ideas_as_the_reader_chose_and_keeps_every_card_reachable() {
    let mut server = Server::start(2).await;
    server.project("AA", &["On its own"]).await;
    // Without an idea there is nothing to choose, and the columns show.
    let page = server.page("/p/AA").await.body;
    assert!(page.contains("action=\"/board-choice\" hidden"), "{page}");
    assert!(page.contains("class=\"board\""), "{page}");
    let first = server.plan("AA", "Basket", 2).await;
    let second = server.plan("AA", "Search", 14).await;

    // Detailed, the ideas alone: newest first, and the loose card in its list.
    let board = server.page("/p/AA/board").await.body;
    let at = |text: &str, body: &str| body.find(text).unwrap_or(usize::MAX);
    let row = |n: i64| format!("<li class=\"idea\" data-idea=\"{n}\"");
    assert!(
        at(&row(second), &board) < at(&row(first), &board),
        "{board}"
    );
    assert!(!board.contains("class=\"board\""), "{board}");
    assert!(board.contains(">On its own</a>"), "{board}");
    // Many tasks: a smooth bar and groups of five.
    let many = &board[at(&row(second), &board)..at(&row(first), &board)];
    for text in [
        "Next \u{b7} 14",
        "class=\"idea-meter\"",
        "Open all 14 tasks",
    ] {
        assert!(many.contains(text), "missing {text:?}: {many}");
    }
    assert_eq!(many.matches("data-older").count(), 9, "{many}");
    let few = &board[at(&row(first), &board)..];
    assert!(few.contains("Build \u{b7} 0 of 2"), "{few}");
    assert!(!board.contains("style="), "{board}");

    // The cycle that is planned can be started from here; its ideas come first.
    assert!(!board.contains("class=\"ideas surface-card now-cycle\""));
    let cycle = server
        .send_json("POST", "/projects/AA/cycles", json!({"name": "Cycle 1"}))
        .await["id"]
        .as_i64()
        .unwrap();
    server
        .send_json(
            "PUT",
            &format!("/projects/AA/issues/{}/cycle", first + 1),
            json!({ "cycle_id": cycle }),
        )
        .await;
    // A cycle opens only with cards that say what to do and for whom. A
    // person's own team starts nothing.

    server
        .send_json(
            "PATCH",
            &format!("/projects/AA/issues/{}", first + 1),
            json!({"description": "Do it.", "assignee_id": 1}),
        )
        .await;
    let board = server.page("/p/AA/board").await.body;
    assert!(board.contains("No cycle is open"), "{board}");
    assert!(board.contains("Start cycle"), "{board}");
    assert!(!board.contains("data-in-cycle"), "{board}");
    server
        .send_json(
            "POST",
            &format!("/projects/AA/cycles/{cycle}/state"),
            json!({"state": "open"}),
        )
        .await;
    let board = server.page("/p/AA/board").await.body;
    assert!(
        at(&row(first), &board) < at(&row(second), &board),
        "{board}"
    );
    for text in ["0 of 1 card done", "1 of 2 tasks", "data-in-cycle"] {
        assert!(board.contains(text), "missing {text:?}: {board}");
    }
    let dashboard = server.page("/dashboard/live").await.body;
    assert!(dashboard.contains(">Cycle 1</a>"), "{dashboard}");

    // Task cards: the columns beside the list, each task naming its idea.
    let (status, to) = server.form("/board-choice", "project=AA&tasks=1").await;
    assert_eq!((status, to.as_str()), (303, "/p/AA"));
    let board = server.page("/p/AA/board").await.body;
    assert!(board.contains("class=\"board\"") && board.contains(&row(first)));
    let card = board_card(&board, &format!("AA-{}", first + 1));
    assert!(
        card.contains("class=\"card-idea\"") && card.contains("Basket"),
        "{card}"
    );
    assert!(!board_card(&board, "AA-1").contains("card-idea"));

    // Compact: the ideas are cards that can be dragged, the tasks inside them.
    let choice = "project=AA&view=compact&tasks=0";
    assert_eq!(server.form("/board-choice", choice).await.0, 303);
    let board = server.page("/p/AA/board").await.body;
    assert!(!board.contains("class=\"idea\""), "{board}");
    let idea = board_card(&board, &format!("AA-{first}"));
    assert!(
        idea.contains("draggable=\"true\"") && idea.contains("Tasks 0/2"),
        "{idea}"
    );
    assert!(!board.contains("class=\"card-idea\""), "{board}");
    let page = server.page("/p/AA").await.body;
    assert!(
        page.contains("value=\"compact\" aria-pressed=\"true\""),
        "{page}"
    );

    let (status, _) = server.form("/board-choice", "project=AA&view=huge").await;
    assert_eq!(status, 422);
    server.shutdown().await;
}

#[tokio::test]
async fn a_long_finished_column_starts_with_its_newest_cards() {
    let mut server = Server::start(2).await;
    server.project("AA", &[]).await;
    let done = server.column("AA", "completed").await;
    for n in 1..=12 {
        server
            .card(
                "AA",
                json!({"title": format!("old {n}"), "column_id": done}),
            )
            .await;
    }
    let board = server.page("/p/AA/board").await.body;
    assert_eq!(board.matches("data-older").count(), 2, "{board}");
    for number in ["AA-1", "AA-2"] {
        assert!(board_card(&board, number).contains("data-older"), "{board}");
    }
    assert!(board.contains("Show 2 older"), "{board}");
    assert!(
        board.contains("data-variant=\"secondary\">12</span>"),
        "{board}"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn the_dashboard_shows_three_needs_of_a_project_and_a_way_to_the_rest() {
    let mut server = Server::start(2).await;
    server.project("AA", &["calm"]).await;
    server.project("BB", &[]).await;
    for title in ["one", "two", "three", "four"] {
        let idea = server
            .send_json("POST", "/projects/BB/idea-cards", json!({ "title": title }))
            .await["number"]
            .as_i64()
            .unwrap();
        server
            .card("BB", json!({"title": "part", "parent": idea}))
            .await;
    }
    let page = server.page("/dashboard/live").await.body;
    let at = |key: &str| page.find(&format!("data-project=\"{key}\"")).unwrap();
    assert!(
        at("BB") < at("AA"),
        "the project that needs the owner is first"
    );
    assert_eq!(page.matches("Review the plan").count(), 3, "{page}");
    for text in ["4 need you", "1 more on the board", "in 1 of 2 projects"] {
        assert!(page.contains(text), "missing {text:?}: {page}");
    }
    assert!(page[at("AA")..].contains("Needs nothing"), "{page}");
    server.shutdown().await;
}
