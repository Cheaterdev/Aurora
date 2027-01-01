//! The Teams tab of Settings: the list, and the window a team of people is
//! made, edited, filled and deleted in.

use std::net::SocketAddr;

use aurora_store::{Store, auth, now_millis};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct Resp {
    status: u16,
    head: String,
    body: String,
}

async fn send(addr: SocketAddr, method: &str, path: &str, cookie: &str, body: &str) -> Resp {
    let text = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Cookie: {cookie}\r\nOrigin: http://localhost\r\n\
         Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(text.as_bytes()).await.unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    Resp {
        status: head.split(' ').nth(1).unwrap().parse().unwrap(),
        head: head.to_ascii_lowercase(),
        body: body.to_string(),
    }
}

struct Server {
    addr: SocketAddr,
    store: Store,
    owner: String,
    _dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        // The server task still holds the store; its folder goes next.
        self.store.close_blocking();
    }
}

impl Server {
    async fn start() -> Server {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(aurora::serve(
            listener,
            store.clone(),
            std::future::pending(),
            aurora::ShutdownHooks::new(),
        ));
        let resp = send(
            addr,
            "POST",
            "/setup",
            "",
            "name=owner&password=Correct-Horse-Battery-9",
        )
        .await;
        assert_eq!(resp.status, 303, "{}", resp.body);
        let owner = resp
            .head
            .lines()
            .find_map(|line| line.strip_prefix("set-cookie: "))
            .and_then(|value| value.split(';').next())
            .unwrap()
            .to_string();
        Server {
            addr,
            store,
            owner,
            _dir: dir,
        }
    }

    async fn get(&self, path: &str, cookie: &str) -> Resp {
        send(self.addr, "GET", path, cookie, "").await
    }

    async fn post(&self, path: &str, body: &str) -> Resp {
        send(self.addr, "POST", path, &self.owner, body).await
    }

    async fn number(&self, sql: &'static str) -> i64 {
        self.store
            .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .await
            .unwrap()
    }

    /// A member (user 70) with a session.
    async fn member(&self) -> String {
        let token = self
            .store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO user (id, name, kind, role)
                     VALUES (70, 'maria', 'human', 'member')",
                    [],
                )?;
                Ok(auth::open_session(tx, now_millis(), 70)?.token)
            })
            .await
            .unwrap();
        let name = self.owner.split('=').next().unwrap();
        format!("{name}={token}")
    }
}

#[tokio::test]
async fn an_agent_team_is_made_from_the_new_team_dialog_and_opens_its_window() {
    let server = Server::start().await;
    let new = "request_id=form-agent-0001&name=builder&description=Builds&sort=agent";
    let made = server.post("/settings/teams/new", new).await;
    assert_eq!(made.status, 303, "{}", made.body);
    let team = server.number("SELECT user_id FROM agent").await;
    let window = format!("&team={team}&section=projects");
    assert!(made.head.contains(&window), "{}", made.head);
    // Sent twice, one team.
    assert_eq!(server.post("/settings/teams/new", new).await.status, 303);
    assert_eq!(server.number("SELECT COUNT(*) FROM agent").await, 1);
    assert_eq!(
        server
            .number("SELECT COUNT(*) FROM human_team WHERE personal_of IS NULL")
            .await,
        0
    );

    let page = server
        .get(
            &format!("/settings/teams?done=created{window}"),
            &server.owner,
        )
        .await;
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("data-form=\"edit-agent\""));
    assert!(page.body.contains("data-thing=\"/settings/teams?team="));
    assert!(page.body.contains("The team was made."));
}

const TEAM: &str = "SELECT user_id FROM human_team WHERE personal_of IS NULL";
const MEMBERS: &str = "SELECT COUNT(*) FROM human_team_member m JOIN human_team h
     ON h.user_id = m.team_user_id WHERE h.personal_of IS NULL";

#[tokio::test]
async fn a_team_of_people_is_made_filled_edited_switched_off_and_deleted() {
    let server = Server::start().await;
    let member = server.member().await;

    let empty = server.get("/settings/teams", &server.owner).await;
    assert_eq!(empty.status, 200, "{}", empty.body);
    assert!(empty.body.contains("No human team yet."));
    assert!(empty.body.contains("owner-team"));
    assert!(empty.body.contains("action=\"/settings/teams/new\""));

    let new = "request_id=form-team-0001&name=infra&description=The+machines";
    let made = server.post("/settings/teams/new", new).await;
    assert_eq!(made.status, 303, "{}", made.body);
    let team = server.number(TEAM).await;
    let window = format!("&team={team}&section=members");
    assert!(made.head.contains(&window), "{}", made.head);
    // Sent twice, one team.
    assert_eq!(server.post("/settings/teams/new", new).await.status, 303);
    let count = "SELECT COUNT(*) FROM human_team WHERE personal_of IS NULL";
    assert_eq!(server.number(count).await, 1);

    let taken = server
        .post(
            "/settings/teams/new",
            "request_id=form-team-0002&name=infra",
        )
        .await;
    assert!(taken.status >= 400, "{}", taken.body);
    assert!(taken.body.contains("id=\"new-team-name-error\""));

    let added = server
        .post(
            &format!("/settings/teams/{team}/members"),
            "request_id=form-team-0003&person=70",
        )
        .await;
    assert_eq!(added.status, 303, "{}", added.body);
    assert_eq!(server.number(MEMBERS).await, 1);
    let page = server
        .get(
            &format!("/settings/teams?done=saved{window}"),
            &server.owner,
        )
        .await;
    assert!(page.body.contains("data-thing=\"/settings/teams?team="));
    assert!(page.body.contains("Remove maria"));

    let read = server.get("/settings/teams", &member).await;
    assert_eq!(read.status, 200, "{}", read.body);
    assert!(read.body.contains("infra"));
    assert!(!read.body.contains("action=\"/settings/teams/"));
    let refused = send(
        server.addr,
        "POST",
        &format!("/settings/teams/{team}/delete"),
        &member,
        "request_id=form-team-0004",
    )
    .await;
    assert_eq!(refused.status, 403, "{}", refused.body);

    let removed = server
        .post(
            &format!("/settings/teams/{team}/members/70/remove"),
            "request_id=form-team-0005",
        )
        .await;
    assert_eq!(removed.status, 303, "{}", removed.body);
    assert_eq!(server.number(MEMBERS).await, 0);

    // The switch is left out of the form when it is off.
    let saved = server
        .post(
            &format!("/settings/teams/{team}/save"),
            "request_id=form-team-0006&name=ops&description=Hands&duty=role",
        )
        .await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    let off = "SELECT COUNT(*) FROM human_team h JOIN user u ON u.id = h.user_id
         WHERE u.name = 'ops' AND u.disabled = 1 AND h.duty = 'role'";
    assert_eq!(server.number(off).await, 1);
    let page = server.get("/settings/teams", &server.owner).await;
    assert!(page.body.contains("data-off"));

    let deleted = server
        .post(
            &format!("/settings/teams/{team}/delete"),
            "request_id=form-team-0007",
        )
        .await;
    assert_eq!(deleted.status, 303, "{}", deleted.body);
    let page = server.get("/settings/teams", &server.owner).await;
    assert!(page.body.contains("No human team yet."));
}

async fn project(server: &Server, key: &str, name: &str) {
    let (key, name) = (key.to_string(), name.to_string());
    server
        .store
        .write(move |tx| {
            let owner = aurora_store::auth::Principal {
                user_id: 1,
                role: auth::Role::Owner,
                scope: auth::Scope::Write,
            };
            aurora_store::projects::create_project(tx, now_millis(), &owner, &key, &name, None)
                .map(drop)
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn an_agent_team_is_given_a_project_and_its_waiting_instructions_are_approved() {
    let server = Server::start().await;
    project(&server, "TRK", "Aurora").await;
    let new = "request_id=form-area-0001&name=ui&description=Pages&sort=agent";
    assert_eq!(server.post("/settings/teams/new", new).await.status, 303);
    let team = server.number("SELECT user_id FROM agent").await;
    let window = format!("/settings/teams?team={team}&section=projects");

    let page = server.get(&window, &server.owner).await;
    assert!(page.body.contains("No project yet"), "{}", page.body);
    assert!(!page.body.contains("name=\"project\" value=\"TRK\""));

    let added = server
        .post(
            &format!("/settings/teams/{team}/projects"),
            "request_id=form-area-0002&project=TRK",
        )
        .await;
    assert_eq!(added.status, 303, "{}", added.body);
    let allowed = "SELECT COUNT(*) FROM agent_project";
    assert_eq!(server.number(allowed).await, 1);
    let history = server.get(&window, &server.owner).await;
    for part in [
        "data-section=\"history\"",
        "Made the team",
        "Changed projects",
    ] {
        assert!(history.body.contains(part), "{part}: {}", history.body);
    }
    let area = server
        .number("SELECT id FROM project_context WHERE team_user_id IS NOT NULL")
        .await;

    let saved = server
        .post(
            &format!("/settings/teams/{team}/areas"),
            &format!(
                "request_id=form-area-0003&project=TRK&area={area}\
                 &instructions=Mockup+first&paths=pages%2F%0D%0Aassets%2F&limit=on"
            ),
        )
        .await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    let stored = "SELECT COUNT(*) FROM project_context WHERE instructions = 'Mockup first'
         AND limit_paths = 1 AND json_array_length(paths) = 2";
    assert_eq!(server.number(stored).await, 1);

    // A refused folder keeps what was typed.
    let refused = server
        .post(
            &format!("/settings/teams/{team}/areas"),
            &format!(
                "request_id=form-area-0004&project=TRK&area={area}&instructions=Kept+text&paths=%40ui"
            ),
        )
        .await;
    assert!(refused.status >= 400, "{}", refused.body);
    assert!(refused.body.contains("Kept text"));
    assert!(refused.body.contains("data-unsaved"));

    // The team writes a new text; it waits.
    server
        .store
        .write(move |tx| {
            tx.execute(
                "INSERT INTO project_context_version
                     (context_id, version, instructions, author_id, created)
                 SELECT ?1, MAX(version) + 1, 'Ship at once', ?2, 1
                 FROM project_context_version WHERE context_id = ?1",
                [area, team],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let waiting = server.get(&window, &server.owner).await;
    for part in [
        "Waiting for approval",
        "Approve these instructions",
        "Versions of the instructions",
        "Ship at once",
        "Remove from this project",
    ] {
        assert!(waiting.body.contains(part), "{part}");
    }
    let version = server
        .number("SELECT MAX(version) FROM project_context_version")
        .await;
    let approved = server
        .post(
            &format!("/settings/teams/{team}/areas/approve"),
            &format!("request_id=form-area-0005&project=TRK&area={area}&version={version}"),
        )
        .await;
    assert_eq!(approved.status, 303, "{}", approved.body);
    let in_force = "SELECT COUNT(*) FROM project_context WHERE instructions = 'Ship at once'";
    assert_eq!(server.number(in_force).await, 1);

    let removed = server
        .post(
            &format!("/settings/teams/{team}/areas/remove"),
            &format!("request_id=form-area-0006&project=TRK&area={area}"),
        )
        .await;
    assert_eq!(removed.status, 303, "{}", removed.body);
    assert_eq!(server.number(allowed).await, 0);

    // It is left without a team, and the project's settings give it away again.
    let settings = server.get("/p/TRK/settings/teams", &server.owner).await;
    assert_eq!(settings.status, 200, "{}", settings.body);
    assert!(settings.body.contains("Areas without a team"));
    assert!(settings.body.contains("Give to a team"));
    assert!(settings.body.contains("data-form=\"shared-paths\""));
    let given = server
        .post(
            "/p/TRK/settings/teams/give",
            &format!("request_id=form-area-0007&area={area}&team={team}"),
        )
        .await;
    assert_eq!(given.status, 303, "{}", given.body);
    assert_eq!(server.number(allowed).await, 1);
    let held = server.get("/p/TRK/settings/teams", &server.owner).await;
    assert!(!held.body.contains("Areas without a team"));
    assert!(held.body.contains(&format!("section=area-{area}")));
}

#[tokio::test]
async fn a_team_of_people_gets_a_project_and_an_area_without_a_team_is_archived() {
    let server = Server::start().await;
    project(&server, "TRK", "Aurora").await;
    let member = server.member().await;
    let new = "request_id=form-infra-001&name=infra";
    assert_eq!(server.post("/settings/teams/new", new).await.status, 303);
    let team = server.number(TEAM).await;

    let added = server
        .post(
            &format!("/settings/teams/{team}/projects"),
            "request_id=form-infra-002&project=TRK",
        )
        .await;
    assert_eq!(added.status, 303, "{}", added.body);
    // Aurora cannot limit a person's own agent.
    let area = server
        .number("SELECT id FROM project_context WHERE limit_paths = 0")
        .await;
    let saved = server
        .post(
            &format!("/settings/teams/{team}/areas"),
            &format!(
                "request_id=form-infra-003&project=TRK&area={area}&instructions=&paths=deploy%2F"
            ),
        )
        .await;
    assert_eq!(saved.status, 303, "{}", saved.body);

    let window = format!("/settings/teams?team={team}");
    let page = server.get(&window, &server.owner).await;
    for part in [
        "Folders are hints for the member",
        "Members' agents",
        "Connect an assistant",
        "History",
        "Changed projects",
    ] {
        let part = part.replace('\'', "&#39;");
        let plain = part.replace("&#39;", "'");
        assert!(
            page.body.contains(&part) || page.body.contains(&plain),
            "{plain}"
        );
    }

    let read = server.get(&window, &member).await;
    assert!(read.body.contains("deploy"), "{}", read.body);
    assert!(!read.body.contains("action=\"/settings/teams/"));
    let refused = send(
        server.addr,
        "POST",
        &format!("/settings/teams/{team}/areas/remove"),
        &member,
        &format!("request_id=form-infra-004&project=TRK&area={area}"),
    )
    .await;
    assert_eq!(refused.status, 403, "{}", refused.body);

    let removed = server
        .post(
            &format!("/settings/teams/{team}/areas/remove"),
            &format!("request_id=form-infra-005&project=TRK&area={area}"),
        )
        .await;
    assert_eq!(removed.status, 303, "{}", removed.body);
    let archived = server
        .post(
            "/p/TRK/settings/teams/archive",
            &format!("request_id=form-infra-006&area={area}"),
        )
        .await;
    assert_eq!(archived.status, 303, "{}", archived.body);
    let gone = "SELECT COUNT(*) FROM project_context WHERE archived = 1";
    assert_eq!(server.number(gone).await, 1);
}
