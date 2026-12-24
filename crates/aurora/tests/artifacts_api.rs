//! Artifacts over HTTP: upload, revisions, download, repeated requests, size
//! limits, what a served file may do in the browser, and a crash during an
//! upload (real binary, killed at the failpoints).

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aurora_store::Store;
use aurora_store::artifacts::hash_of;
use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::{issues, projects};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::common;
use crate::common::harness::{Server, assert_checks_green, bootstrap, count};

struct Answer {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|_| panic!("not JSON ({}): {:?}", self.status, self.head))
    }

    /// The value of a response header, whatever the case of its name.
    fn header(&self, name: &str) -> Option<String> {
        self.head.lines().skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
    }
}

/// One request on its own blocking connection; `Err` when the server died.
fn send(
    addr: &str,
    key: Option<&str>,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<Answer> {
    let mut stream = TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    stream.set_write_timeout(Some(Duration::from_secs(60)))?;
    let mut head =
        format!("{method} /api/v1{path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    if let Some(key) = key {
        head.push_str(&format!("Authorization: Bearer {key}\r\n"));
    }
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    stream.write_all(head.as_bytes())?;
    // The server may answer 413 and close before it has read all of a large
    // body; the answer is what matters then.
    let _ = stream.write_all(body);
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "no response"))?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| std::io::Error::other("bad status line"))?;
    let mut body = raw[split + 4..].to_vec();
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        body = dechunk(&body);
    }
    Ok(Answer { status, head, body })
}

fn dechunk(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(line_end) = data.windows(2).position(|w| w == b"\r\n") {
        let Ok(size) = usize::from_str_radix(String::from_utf8_lossy(&data[..line_end]).trim(), 16)
        else {
            break;
        };
        let rest = &data[line_end + 2..];
        if size == 0 || rest.len() < size {
            break;
        }
        out.extend_from_slice(&rest[..size]);
        data = rest[size..].strip_prefix(b"\r\n").unwrap_or(&rest[size..]);
    }
    out
}

struct Api {
    addr: String,
    key: String,
    folder: PathBuf,
    store: Store,
}

impl Drop for Api {
    fn drop(&mut self) {
        self.store.close_blocking();
    }
}

impl Api {
    async fn raw(
        &self,
        key: Option<&str>,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Answer {
        let (addr, key) = (self.addr.clone(), key.map(str::to_string));
        let (method, path) = (method.to_string(), path.to_string());
        let headers: Vec<(String, String)> = headers
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect();
        let body = body.to_vec();
        tokio::task::spawn_blocking(move || {
            let pairs: Vec<(&str, &str)> = headers
                .iter()
                .map(|(a, b)| (a.as_str(), b.as_str()))
                .collect();
            send(&addr, key.as_deref(), &method, &path, &pairs, &body).expect("an answer")
        })
        .await
        .unwrap()
    }

    async fn json(&self, method: &str, path: &str, body: Option<Value>) -> Answer {
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        self.raw(
            Some(&self.key.clone()),
            method,
            path,
            &[("Content-Type", "application/json")],
            body.as_bytes(),
        )
        .await
    }

    /// Uploads `bytes` as a new artifact of TRK-1.
    async fn upload(
        &self,
        name: &str,
        media_type: &str,
        bytes: &[u8],
        idem: Option<&str>,
    ) -> Answer {
        let mut headers = vec![("Content-Type", media_type)];
        if let Some(id) = idem {
            headers.push(("Idempotency-Key", id));
        }
        self.raw(
            Some(&self.key.clone()),
            "POST",
            &format!("/projects/TRK/issues/1/artifacts?name={name}"),
            &headers,
            bytes,
        )
        .await
    }

    /// Every file under the managed folder that is not a temporary one.
    fn stored_files(&self) -> Vec<PathBuf> {
        stored_files(&self.folder)
    }
}

fn stored_files(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(shards) = std::fs::read_dir(folder) else {
        return found;
    };
    for shard in shards.flatten() {
        if let Ok(entries) = std::fs::read_dir(shard.path()) {
            found.extend(entries.flatten().map(|e| e.path()));
        }
    }
    found.sort();
    found
}

const READ_KEY: &str = "aur_artifacts_read_key_tests_only";

async fn start() -> (tempfile::TempDir, Api, oneshot::Sender<()>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let key = common::owner_key(&store).await;
    let addr = listener.local_addr().unwrap().to_string();
    let (stop, stopped) = oneshot::channel::<()>();
    tokio::spawn(aurora::serve(
        listener,
        store.clone(),
        async {
            let _ = stopped.await;
        },
        aurora::ShutdownHooks::new(),
    ));
    store
        .write(|tx| {
            use sha2::{Digest, Sha256};
            tx.execute(
                "INSERT INTO api_key (user_id, name, prefix, key_hash, scope, created)
                 VALUES (1, 'ro', 'aur_arti', ?1, 'read', 1)",
                [format!("{:x}", Sha256::digest(READ_KEY.as_bytes()))],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let api = Api {
        addr,
        key,
        folder: dir.path().join("artifacts"),
        store,
    };
    for project in ["TRK", "OTH"] {
        api.json(
            "POST",
            "/projects",
            Some(json!({"key": project, "name": project})),
        )
        .await;
        api.json(
            "POST",
            &format!("/projects/{project}/issue-types"),
            Some(json!({"name": "Task"})),
        )
        .await;
        let made = api
            .json(
                "POST",
                &format!("/projects/{project}/issues"),
                Some(json!({"title": "one"})),
            )
            .await;
        assert_eq!(made.status, 201);
    }
    (dir, api, stop)
}

fn png(extra: u8) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend_from_slice(&[extra; 64]);
    bytes
}

#[tokio::test]
async fn upload_revision_list_and_download() {
    let (_dir, api, _stop) = start().await;
    let first = png(1);
    let made = api.upload("logo.png", "image/png", &first, None).await;
    assert_eq!(
        made.status,
        201,
        "{:?}",
        String::from_utf8_lossy(&made.body)
    );
    let artifact = made.json();
    let id = artifact["id"].as_i64().unwrap();
    assert_eq!(artifact["kind"], "image");
    assert_eq!(artifact["issue"]["identifier"], "TRK-1");
    assert_eq!(artifact["revision_count"], 1);
    assert_eq!(artifact["revisions"][0]["sha256"], hash_of(&first));
    assert_eq!(artifact["revisions"][0]["size"], first.len());

    // A second revision; the first is still there.
    let second = png(2);
    let added = api
        .raw(
            Some(&api.key.clone()),
            "POST",
            &format!("/projects/TRK/artifacts/{id}/revisions?source_revision=abc123"),
            &[("Content-Type", "image/png")],
            &second,
        )
        .await;
    assert_eq!(added.status, 201);
    assert_eq!(added.json()["revision_count"], 2);
    assert_eq!(added.json()["latest"]["number"], 2);
    assert_eq!(added.json()["latest"]["source_revision"], "abc123");

    let listed = api
        .json("GET", "/projects/TRK/issues/1/artifacts", None)
        .await;
    assert_eq!(listed.json().as_array().unwrap().len(), 1);
    assert_eq!(listed.json()[0]["latest"]["number"], 2);
    let other = api
        .json("GET", "/projects/TRK/issues/2/artifacts", None)
        .await;
    assert_eq!(other.status, 404, "there is no TRK-2");
    let got = api
        .json("GET", &format!("/projects/TRK/artifacts/{id}"), None)
        .await;
    assert_eq!(got.json()["revisions"].as_array().unwrap().len(), 2);
    // Not visible through another project.
    let wrong = api
        .json("GET", &format!("/projects/OTH/artifacts/{id}"), None)
        .await;
    assert_eq!(wrong.status, 404);

    for (number, bytes) in [(1, &first), (2, &second)] {
        let file = api
            .raw(
                Some(&api.key.clone()),
                "GET",
                &format!("/projects/TRK/artifacts/{id}/revisions/{number}/content"),
                &[],
                &[],
            )
            .await;
        assert_eq!(file.status, 200);
        assert_eq!(&file.body, bytes);
        assert_eq!(file.header("content-type").as_deref(), Some("image/png"));
    }
    let missing = api
        .json(
            "GET",
            &format!("/projects/TRK/artifacts/{id}/revisions/3/content"),
            None,
        )
        .await;
    assert_eq!(missing.status, 404);

    // The same bytes under another name are stored once.
    api.upload("copy.png", "image/png", &first, None).await;
    assert_eq!(api.stored_files().len(), 2, "two different files on disk");

    // A name that is taken is a conflict that says what to do.
    let taken = api.upload("logo.png", "image/png", &first, None).await;
    assert_eq!(taken.status, 409);
    assert!(taken.json()["error"].as_str().unwrap().contains("revision"));
}

#[tokio::test]
async fn a_repeated_upload_with_the_same_request_id_applies_once() {
    let (_dir, api, _stop) = start().await;
    let bytes = png(7);
    let first = api
        .upload("a.png", "image/png", &bytes, Some("upload-request-1"))
        .await;
    assert_eq!(first.status, 201);
    let again = api
        .upload("a.png", "image/png", &bytes, Some("upload-request-1"))
        .await;
    assert_eq!(again.status, 201);
    assert_eq!(again.header("idempotent-replay").as_deref(), Some("true"));
    assert_eq!(again.json()["id"], first.json()["id"]);
    let listed = api
        .json("GET", "/projects/TRK/issues/1/artifacts", None)
        .await;
    assert_eq!(listed.json().as_array().unwrap().len(), 1);
    assert_eq!(listed.json()[0]["revision_count"], 1);

    // The same id with another file is refused, not applied.
    let other = api
        .upload("a.png", "image/png", &png(8), Some("upload-request-1"))
        .await;
    assert!(other.status >= 400, "{}", other.status);
    assert_eq!(
        api.stored_files().len(),
        2,
        "the refused file was only stored"
    );
    let listed = api
        .json("GET", "/projects/TRK/issues/1/artifacts", None)
        .await;
    assert_eq!(listed.json()[0]["revision_count"], 1);

    // A repeated revision upload is just as safe.
    let id = first.json()["id"].as_i64().unwrap();
    for _ in 0..2 {
        let r = api
            .raw(
                Some(&api.key.clone()),
                "POST",
                &format!("/projects/TRK/artifacts/{id}/revisions"),
                &[
                    ("Content-Type", "image/png"),
                    ("Idempotency-Key", "revision-request-1"),
                ],
                &png(9),
            )
            .await;
        assert_eq!(r.status, 201);
    }
    let got = api
        .json("GET", &format!("/projects/TRK/artifacts/{id}"), None)
        .await;
    assert_eq!(got.json()["revision_count"], 2);
}

#[tokio::test]
async fn size_limits_refuse_with_a_clear_error_and_store_nothing() {
    let (_dir, api, _stop) = start().await;
    // A file above the old 2 MiB request cap still fits the 25 MiB default.
    let big = vec![5u8; 3 * 1024 * 1024];
    let made = api
        .upload(
            "big.bin",
            "application/octet-stream",
            &big,
            Some("big-upload-1"),
        )
        .await;
    assert_eq!(
        made.status,
        201,
        "{:?}",
        String::from_utf8_lossy(&made.body)
    );
    let again = api
        .upload(
            "big.bin",
            "application/octet-stream",
            &big,
            Some("big-upload-1"),
        )
        .await;
    assert_eq!(again.header("idempotent-replay").as_deref(), Some("true"));
    assert_eq!(api.stored_files().len(), 1);

    let settings = api.json("GET", "/settings/artifacts", None).await.json();
    assert_eq!(settings["max_file_bytes"], 25 * 1024 * 1024);
    assert_eq!(settings["max_project_bytes"], 1024 * 1024 * 1024);

    let set = api
        .json(
            "PUT",
            "/settings/artifacts",
            Some(json!({"max_file_bytes": 100, "max_project_bytes": 150})),
        )
        .await;
    assert_eq!(set.status, 200, "{:?}", String::from_utf8_lossy(&set.body));
    let before = api.stored_files().len();
    let refused = api.upload("c.txt", "text/plain", &[b'x'; 101], None).await;
    assert_eq!(refused.status, 413);
    assert!(
        refused.json()["error"]
            .as_str()
            .unwrap()
            .contains("at most 100")
    );
    assert_eq!(
        api.stored_files().len(),
        before,
        "a refused file is not stored"
    );

    // The project total counts what is already there (the 3 MiB file does).
    let full = api.upload("d.txt", "text/plain", &[b'y'; 60], None).await;
    assert_eq!(full.status, 413);
    assert!(full.json()["error"].as_str().unwrap().contains("project"));

    // Empty files and unknown types are refused too.
    api.json(
        "PUT",
        "/settings/artifacts",
        Some(json!({"max_project_bytes": 0})),
    )
    .await;
    assert_eq!(api.upload("e", "text/plain", b"", None).await.status, 422);
    assert_eq!(
        api.upload("f", "application/x-evil", b"z", None)
            .await
            .status,
        422
    );
    assert_eq!(api.upload("", "text/plain", b"z", None).await.status, 422);
}

#[tokio::test]
async fn served_files_cannot_run_script_in_the_page_origin() {
    let (_dir, api, _stop) = start().await;
    let svg = br#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>"#;
    let html = b"<html><script>alert(1)</script></html>";
    let sneaky = b"<html><script>alert(1)</script></html>";
    let cases: [(&str, &str, &[u8], &str, &str); 6] = [
        (
            "pic.svg",
            "image/svg+xml",
            svg,
            "image/svg+xml",
            "attachment",
        ),
        ("page.html", "text/html", html, "text/html", "attachment"),
        ("note.txt", "text/plain", b"hello", "text/plain", "inline"),
        ("shot.png", "image/png", sneaky, "image/png", "inline"),
        (
            "doc.pdf",
            "application/pdf",
            b"%PDF-1.4",
            "application/pdf",
            "attachment",
        ),
        (
            "data.json",
            "application/json",
            b"{}",
            "application/json",
            "attachment",
        ),
    ];
    for (name, media_type, bytes, served_as, disposition) in cases {
        let made = api.upload(name, media_type, bytes, None).await;
        assert_eq!(made.status, 201, "{name}");
        let id = made.json()["id"].as_i64().unwrap();
        let file = api
            .raw(
                Some(&api.key.clone()),
                "GET",
                &format!("/projects/TRK/artifacts/{id}/revisions/1/content"),
                &[],
                &[],
            )
            .await;
        assert_eq!(file.status, 200, "{name}");
        assert_eq!(file.body, bytes);
        assert_eq!(
            file.header("content-type").as_deref(),
            Some(served_as),
            "{name}"
        );
        let shown = file.header("content-disposition").unwrap();
        assert!(shown.starts_with(disposition), "{name}: {shown}");
        assert_eq!(
            file.header("x-content-type-options").as_deref(),
            Some("nosniff"),
            "{name}"
        );
        let policy = file.header("content-security-policy").unwrap();
        assert!(policy.contains("default-src 'none'"), "{name}: {policy}");
        assert!(policy.contains("sandbox"), "{name}: {policy}");
        assert!(!policy.contains("allow-scripts"), "{name}: {policy}");
    }

    // A name cannot break out of the header.
    let tricky = api.upload("a%22%3Bx.html", "text/plain", b"x", None).await;
    assert_eq!(tricky.status, 201);
    let id = tricky.json()["id"].as_i64().unwrap();
    let file = api
        .json(
            "GET",
            &format!("/projects/TRK/artifacts/{id}/revisions/1/content"),
            None,
        )
        .await;
    assert_eq!(
        file.header("content-disposition").as_deref(),
        Some("inline; filename=\"a__x.html\"")
    );
    // A control character in a name is refused.
    assert_eq!(
        api.upload("a%0D%0AX-Evil%3A%201", "text/plain", b"x", None)
            .await
            .status,
        422
    );
}

#[tokio::test]
async fn uploading_needs_a_write_key_and_a_known_card() {
    let (_dir, api, _stop) = start().await;
    let path = "/projects/TRK/issues/1/artifacts?name=n.txt";
    let headers = [("Content-Type", "text/plain")];
    let anonymous = api.raw(None, "POST", path, &headers, b"x").await;
    assert_eq!(anonymous.status, 401);
    let read_only = api.raw(Some(READ_KEY), "POST", path, &headers, b"x").await;
    assert_eq!(read_only.status, 403);
    let can_read = api
        .raw(
            Some(READ_KEY),
            "GET",
            "/projects/TRK/issues/1/artifacts",
            &[],
            &[],
        )
        .await;
    assert_eq!(can_read.status, 200);
    let no_card = api
        .raw(
            Some(&api.key.clone()),
            "POST",
            "/projects/TRK/issues/9/artifacts?name=n.txt",
            &headers,
            b"x",
        )
        .await;
    assert_eq!(no_card.status, 404);
    let no_name = api
        .raw(
            Some(&api.key.clone()),
            "POST",
            "/projects/TRK/issues/1/artifacts",
            &headers,
            b"x",
        )
        .await;
    assert_eq!(no_name.status, 422);
    // The settings are the owner's.
    let denied = api
        .raw(
            Some(READ_KEY),
            "PUT",
            "/settings/artifacts",
            &[("Content-Type", "application/json")],
            b"{}",
        )
        .await;
    assert_eq!(denied.status, 403);
}

#[tokio::test]
async fn creating_and_adding_a_revision_leave_events() {
    let (_dir, api, _stop) = start().await;
    api.upload("a.txt", "text/plain", b"one", None).await;
    let events = api.json("GET", "/events?limit=500", None).await.json();
    let kinds: Vec<&str> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"artifact.created"), "{kinds:?}");
    assert!(kinds.contains(&"artifact.revision_added"), "{kinds:?}");
}

// ---- review ----

#[tokio::test]
async fn a_person_decides_a_revision_and_a_repeat_changes_nothing() {
    let (_dir, api, _stop) = start().await;
    let id = api.upload("a.png", "image/png", &png(1), None).await.json()["id"]
        .as_i64()
        .unwrap();
    let base = format!("/projects/TRK/artifacts/{id}/revisions/1");

    let pending = api.json("GET", &format!("{base}/review"), None).await;
    assert_eq!(pending.json()["state"], "pending");
    let seen = api
        .json("GET", &format!("/projects/TRK/artifacts/{id}"), None)
        .await;
    assert_eq!(seen.json()["revisions"][0]["review_state"], "pending");

    let body = json!({"decision": "approve", "reason": "fine"});
    let headers = [
        ("Content-Type", "application/json"),
        ("Idempotency-Key", "decide-1"),
    ];
    let first = api
        .raw(
            Some(&api.key.clone()),
            "POST",
            &format!("{base}/review"),
            &headers,
            body.to_string().as_bytes(),
        )
        .await;
    assert_eq!(first.status, 200, "{:?}", first.json());
    assert_eq!(first.json()["state"], "approved");
    let again = api
        .raw(
            Some(&api.key.clone()),
            "POST",
            &format!("{base}/review"),
            &headers,
            body.to_string().as_bytes(),
        )
        .await;
    assert_eq!(again.header("idempotent-replay").as_deref(), Some("true"));
    let review = api
        .json("GET", &format!("{base}/review"), None)
        .await
        .json();
    assert_eq!(review["state"], "approved");
    assert_eq!(review["decisions"].as_array().unwrap().len(), 1);
    assert_eq!(review["decisions"][0]["actor_kind"], "person");
    assert_eq!(review["decisions"][0]["reason"], "fine");

    // A new revision is pending again; the old one takes no decision.
    api.raw(
        Some(&api.key.clone()),
        "POST",
        &format!("/projects/TRK/artifacts/{id}/revisions"),
        &[("Content-Type", "image/png")],
        &png(2),
    )
    .await;
    let second = api
        .json(
            "GET",
            &format!("/projects/TRK/artifacts/{id}/revisions/2/review"),
            None,
        )
        .await;
    assert_eq!(second.json()["state"], "pending");
    let stale = api
        .json(
            "POST",
            &format!("{base}/review"),
            Some(json!({"decision": "reject"})),
        )
        .await;
    assert_eq!(stale.status, 409);

    let bad = api
        .json(
            "POST",
            &format!("{base}/review"),
            Some(json!({"decision": "maybe"})),
        )
        .await;
    assert!(bad.status >= 400 && bad.status < 500, "{}", bad.status);

    let kinds = api.json("GET", "/events?limit=500", None).await.json();
    let decided = kinds["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "artifact.revision_decided")
        .count();
    assert_eq!(decided, 1);
}

#[tokio::test]
async fn a_read_key_cannot_decide_and_comments_are_listed_on_the_revision() {
    let (_dir, api, _stop) = start().await;
    let id = api.upload("a.png", "image/png", &png(1), None).await.json()["id"]
        .as_i64()
        .unwrap();
    let base = format!("/projects/TRK/artifacts/{id}/revisions/1");
    let headers = [("Content-Type", "application/json")];
    let denied = api
        .raw(
            Some(READ_KEY),
            "POST",
            &format!("{base}/review"),
            &headers,
            br#"{"decision":"approve"}"#,
        )
        .await;
    assert_eq!(denied.status, 403);
    let denied = api
        .raw(
            Some(READ_KEY),
            "POST",
            &format!("{base}/comments"),
            &headers,
            br#"{"body":"hi"}"#,
        )
        .await;
    assert_eq!(denied.status, 403);

    let made = api
        .json(
            "POST",
            &format!("{base}/comments"),
            Some(json!({"body": "cut off"})),
        )
        .await;
    assert_eq!(made.status, 201);
    let listed = api.json("GET", &format!("{base}/comments"), None).await;
    assert_eq!(listed.json().as_array().unwrap().len(), 1);
    assert_eq!(listed.json()[0]["body"], "cut off");
    let card = api
        .json("GET", "/projects/TRK/issues/1/comments", None)
        .await;
    assert!(!card.json().to_string().contains("cut off"));
}

#[tokio::test]
async fn the_policy_option_is_off_by_default_and_the_owner_turns_it_on() {
    let (_dir, api, _stop) = start().await;
    let before = api
        .json("GET", "/projects/TRK/completion-policy", None)
        .await;
    assert_eq!(before.json()["require_artifacts_approved"], false);
    let set = api
        .json(
            "PATCH",
            "/projects/TRK/completion-policy",
            Some(json!({"require_artifacts_approved": true})),
        )
        .await;
    assert_eq!(set.status, 200, "{:?}", set.json());
    assert_eq!(set.json()["require_artifacts_approved"], true);
}

// ---- a crash during an upload ----

const READY: Duration = Duration::from_secs(60);
const DIES: Duration = Duration::from_secs(30);
const REQUEST: &str = "artifact-crash-upload-1";

fn prepare(dir: &Path) -> (PathBuf, String) {
    let db = dir.join("test.db");
    let key = bootstrap(&db);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a runtime");
    runtime.block_on(async {
        let store = Store::open(&db).expect("open");
        store
            .write(|tx| {
                let now = aurora_store::now_millis();
                let owner = Principal {
                    user_id: 1,
                    role: Role::Owner,
                    scope: Scope::Write,
                };
                projects::create_project(tx, now - 1_000, &owner, "DEMO", "Demo", None)?;
                projects::create_issue_type(tx, now - 1_000, &owner, "DEMO", "Task")?;
                let new = serde_json::from_value(json!({"title": "card 1"}))?;
                issues::create_issue(tx, now - 1_000, &owner, "DEMO", new)?;
                Ok(())
            })
            .await
            .expect("prepared");
        store.close().await;
    });
    (db, key)
}

fn upload_once(server: &Server, key: &str, bytes: &[u8]) -> std::io::Result<Answer> {
    send(
        &server.addr,
        Some(key),
        "POST",
        "/projects/DEMO/issues/1/artifacts?name=shot.png",
        &[("Content-Type", "image/png"), ("Idempotency-Key", REQUEST)],
        bytes,
    )
}

/// Every stored file is whole (its name is the hash of its bytes) and every
/// revision row has its file.
fn assert_files_whole(db: &Path, when: &str) {
    let folder = db.parent().unwrap().join("artifacts");
    for path in stored_files(&folder) {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.ends_with(".tmp") {
            continue;
        }
        assert_eq!(
            hash_of(&std::fs::read(&path).unwrap()),
            name,
            "{when}: {path:?}"
        );
    }
    let conn = aurora_store::rusqlite::Connection::open_with_flags(
        db,
        aurora_store::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let mut stmt = conn
        .prepare("SELECT sha256 FROM artifact_revision WHERE sha256 IS NOT NULL")
        .unwrap();
    let hashes: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for sha in hashes {
        let path = folder.join(&sha[..2]).join(&sha);
        assert!(path.is_file(), "{when}: a revision without its file {sha}");
    }
}

fn finals(db: &Path) -> Vec<PathBuf> {
    stored_files(&db.parent().unwrap().join("artifacts"))
        .into_iter()
        .filter(|p| !p.to_string_lossy().ends_with(".tmp"))
        .collect()
}

#[test]
fn a_crash_during_an_upload_leaves_no_partial_file_and_no_row() {
    let bytes = png(3);
    for (point, rows, files) in [
        ("artifact_mid_upload", 0, 0),
        ("artifact_before_row", 0, 1),
        ("before_commit:2", 0, 1),
        ("after_commit:2", 1, 1),
    ] {
        let dir = tempfile::tempdir().expect("a folder");
        let (db, key) = prepare(dir.path());

        let spec = if point.contains(':') {
            point.to_string()
        } else {
            format!("{point}:1")
        };
        let mut server = Server::spawn(&db, Some(&spec));
        server.wait_ready(READY).expect("ready");
        let answer = upload_once(&server, &key, &bytes);
        assert!(
            answer.is_err(),
            "{point}: the server should have died during the upload"
        );
        assert!(server.wait_exit(DIES).is_some(), "{point}: still running");
        drop(server);

        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM artifact_revision"),
            rows,
            "{point}: rows"
        );
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM event WHERE kind LIKE 'artifact.%'"
            ),
            rows * 2,
            "{point}: events"
        );
        assert_eq!(
            finals(&db).len(),
            files,
            "{point}: files under a final name"
        );
        assert_files_whole(&db, point);
        assert_checks_green(&db, &format!("after the crash at {point}"));

        let mut server = Server::spawn(&db, None);
        server.wait_ready(READY).expect("ready again");
        for _ in 0..2 {
            let answer = upload_once(&server, &key, &bytes).expect("answered");
            assert_eq!(answer.status, 201, "{point}: the retry");
        }
        server.kill();
        assert_eq!(count(&db, "SELECT COUNT(*) FROM artifact"), 1, "{point}");
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM artifact_revision"),
            1,
            "{point}: applied once"
        );
        assert_eq!(finals(&db).len(), 1, "{point}: one file");
        assert_files_whole(&db, &format!("after the retry at {point}"));
        assert_checks_green(&db, &format!("after the retry at {point}"));
    }
}

fn call(
    server: &Server,
    key: &str,
    method: &str,
    path: &str,
    body: &[u8],
) -> std::io::Result<Answer> {
    let kind = [("Content-Type", "application/json")];
    send(&server.addr, Some(key), method, path, &kind, body)
}

#[test]
fn a_crash_between_marking_and_deleting_is_finished_at_the_next_start() {
    let dir = tempfile::tempdir().expect("a folder");
    let (db, key) = prepare(dir.path());
    let mut server = Server::spawn(&db, Some("artifact_before_delete:1"));
    server.wait_ready(READY).expect("ready");
    assert_eq!(upload_once(&server, &key, &png(1)).unwrap().status, 201);
    let added = send(
        &server.addr,
        Some(&key),
        "POST",
        "/projects/DEMO/artifacts/1/revisions",
        &[("Content-Type", "image/png")],
        &png(2),
    )
    .unwrap();
    assert_eq!(added.status, 201);
    let set = call(
        &server,
        &key,
        "PUT",
        "/projects/DEMO/artifacts/retention",
        br#"{"max_revisions":1}"#,
    )
    .unwrap();
    assert_eq!(set.json()["would_remove"][0]["revision"], 1);
    let run = "/projects/DEMO/artifacts/retention/run";
    assert!(call(&server, &key, "POST", run, b"").is_err());
    assert!(server.wait_exit(DIES).is_some(), "still running");
    drop(server);

    let marked = "SELECT COUNT(*) FROM artifact_revision WHERE file_removed IS NOT NULL";
    assert_eq!(count(&db, marked), 1);
    assert_eq!(finals(&db).len(), 2, "marked, not yet deleted");

    let mut server = Server::spawn(&db, None);
    server.wait_ready(READY).expect("ready again");
    for _ in 0..2 {
        assert_eq!(call(&server, &key, "POST", run, b"").unwrap().status, 200);
    }
    let gone = call(
        &server,
        &key,
        "GET",
        "/projects/DEMO/artifacts/1/revisions/1/content",
        b"",
    )
    .unwrap();
    assert_eq!(gone.status, 410);
    let page = call(&server, &key, "GET", "/projects/DEMO/artifacts/1", b"").unwrap();
    assert!(page.json()["revisions"][0]["file_removed"].is_i64());
    server.kill();
    assert_eq!(finals(&db).len(), 1);
    assert_checks_green(&db, "after retention");
}
