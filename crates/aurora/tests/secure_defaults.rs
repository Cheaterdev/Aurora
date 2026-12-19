//! TLS, secure cookies, rate limits, security headers, and that no secret
//! reaches a log line or an event.

use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use aurora::shield::{Limits, Security, Settings};
use aurora_store::Store;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

const PASSWORD: &str = "correct horse battery";
const CSRF: (&str, &str) = ("X-Requested-With", "aurora");

struct Reply {
    status: u16,
    /// Status line and headers, one per line.
    head: String,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().find_map(|line| {
            let (found, value) = line.split_once(':')?;
            found.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }

    fn json(&self) -> Value {
        serde_json::from_str(self.body.trim()).unwrap_or(Value::Null)
    }
}

async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> Reply {
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let extra: String = headers
        .iter()
        .map(|(n, v)| format!("{n}: {v}\r\n"))
        .collect();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{extra}\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    // A TLS peer that closes without close_notify ends the read with an error; keep what arrived.
    while let Ok(n) = stream.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
    }
    let raw = String::from_utf8_lossy(&raw).into_owned();
    let (head, text) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    Reply {
        status,
        head: head.to_string(),
        body: text.to_string(),
    }
}

struct Certificate {
    _dir: tempfile::TempDir,
    cert: PathBuf,
    key: PathBuf,
    der: CertificateDer<'static>,
}

/// Generated here, so no key file is ever committed.
fn certificate() -> Certificate {
    let made = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cert = dir.path().join("cert.pem");
    let key = dir.path().join("key.pem");
    std::fs::write(&cert, made.cert.pem()).unwrap();
    std::fs::write(&key, made.signing_key.serialize_pem()).unwrap();
    Certificate {
        der: made.cert.der().clone(),
        cert,
        key,
        _dir: dir,
    }
}

struct Server {
    addr: SocketAddr,
    store: Store,
    stop: oneshot::Sender<()>,
    handle: tokio::task::JoinHandle<anyhow::Result<()>>,
    tls: Option<TlsConnector>,
    _dir: tempfile::TempDir,
}

fn limits_off() -> Limits {
    Limits {
        signin_per_user: 0,
        signin_per_address: 0,
        api_per_key: 0,
        api_per_address: 0,
    }
}

impl Server {
    async fn start(settings: Settings) -> Server {
        Server::start_with(settings, None).await
    }

    async fn start_tls(settings: Settings, cert: &Certificate) -> Server {
        Server::start_with(settings, Some(cert)).await
    }

    async fn start_with(mut settings: Settings, cert: Option<&Certificate>) -> Server {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let (tls, connector) = match cert {
            Some(cert) => {
                settings.secure_cookies = true;
                settings.hsts = true;
                let acceptor = aurora::tls::load_acceptor(&cert.cert, &cert.key).unwrap();
                let mut roots = RootCertStore::empty();
                roots.add(cert.der.clone()).unwrap();
                let client = ClientConfig::builder_with_provider(Arc::new(
                    tokio_rustls::rustls::crypto::ring::default_provider(),
                ))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
                (Some(acceptor), Some(TlsConnector::from(Arc::new(client))))
            }
            None => (None, None),
        };
        let handle = tokio::spawn(aurora::serve_secure(
            listener,
            store.clone(),
            async {
                let _ = stopped.await;
            },
            aurora::ShutdownHooks::new(),
            None,
            Security {
                settings,
                tls,
                ..Security::default()
            },
        ));
        Server {
            addr,
            store,
            stop,
            handle,
            tls: connector,
            _dir: dir,
        }
    }

    async fn finish(self) {
        self.stop.send(()).unwrap();
        self.handle.await.unwrap().unwrap();
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> Reply {
        let tcp = TcpStream::connect(self.addr).await.unwrap();
        match &self.tls {
            Some(connector) => {
                let name = ServerName::try_from("localhost").unwrap();
                let stream = connector.connect(name, tcp).await.unwrap();
                exchange(stream, method, path, headers, body).await
            }
            None => exchange(tcp, method, path, headers, body).await,
        }
    }

    async fn api(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> Reply {
        self.send(method, &format!("/api/v1{path}"), headers, body)
            .await
    }

    async fn setup(&self) {
        let reply = self
            .api(
                "POST",
                "/setup",
                &[],
                Some(json!({"name": "Ada", "password": PASSWORD})),
            )
            .await;
        assert_eq!(reply.status, 201, "{}", reply.body);
    }

    async fn sign_in(&self, name: &str, password: &str, headers: &[(&str, &str)]) -> Reply {
        self.api(
            "POST",
            "/auth/sign-in",
            headers,
            Some(json!({"name": name, "password": password})),
        )
        .await
    }
}

fn cookie_pair(reply: &Reply) -> String {
    reply
        .header("set-cookie")
        .map(|set| set.split(';').next().unwrap_or("").to_string())
        .unwrap_or_default()
}

// ---- TLS ----

#[tokio::test]
async fn https_works_with_a_provided_certificate_and_plain_http_to_that_port_fails() {
    let cert = certificate();
    let server = Server::start_tls(Settings::default(), &cert).await;

    let health = server.send("GET", "/health", &[], None).await;
    assert_eq!(health.status, 200, "{}", health.head);
    assert!(health.header("strict-transport-security").is_some());

    server.setup().await;
    let signed_in = server.sign_in("Ada", PASSWORD, &[]).await;
    assert_eq!(signed_in.status, 200, "{}", signed_in.body);
    let set = signed_in.header("set-cookie").unwrap().to_string();
    assert!(set.starts_with("__Host-aurora_session="), "{set}");
    for attribute in ["HttpOnly", "SameSite=Lax", "Path=/", "; Secure", "Max-Age="] {
        assert!(set.contains(attribute), "{set}");
    }
    assert!(!set.contains("Domain"), "{set}");

    let cookie = cookie_pair(&signed_in);
    let me = server
        .api("GET", "/auth/me", &[("Cookie", cookie.as_str())], None)
        .await;
    assert_eq!(me.status, 200, "{}", me.body);
    // The unprefixed name is not a session on a secure server.
    let value = cookie.split_once('=').unwrap().1;
    let unprefixed = format!("aurora_session={value}");
    let refused = server
        .api("GET", "/auth/me", &[("Cookie", unprefixed.as_str())], None)
        .await;
    assert_eq!(refused.status, 401);

    // Sign-out clears it under the same name and attributes.
    let out = server
        .api(
            "POST",
            "/auth/sign-out",
            &[("Cookie", cookie.as_str()), CSRF],
            None,
        )
        .await;
    assert_eq!(out.status, 204);
    let cleared = out.header("set-cookie").unwrap();
    assert!(
        cleared.starts_with("__Host-aurora_session=;") && cleared.contains("; Secure"),
        "{cleared}"
    );

    // Plain HTTP on the TLS port gets no answer.
    let mut plain = TcpStream::connect(server.addr).await.unwrap();
    let _ = plain
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await;
    let mut raw = Vec::new();
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        plain.read_to_end(&mut raw),
    )
    .await;
    assert!(
        !String::from_utf8_lossy(&raw).contains("HTTP/1.1 200"),
        "plain HTTP was answered: {}",
        String::from_utf8_lossy(&raw)
    );
    // And the server still serves TLS afterwards.
    assert_eq!(server.send("GET", "/health", &[], None).await.status, 200);
    server.finish().await;
}

#[tokio::test]
async fn a_bad_certificate_or_key_is_refused_without_printing_key_material() {
    let good = certificate();
    let other = certificate();
    let dir = tempfile::tempdir().unwrap();

    let secret = "SUPERSECRETKEYMATERIAL";
    let garbage = dir.path().join("garbage.pem");
    std::fs::write(
        &garbage,
        format!("-----BEGIN PRIVATE KEY-----\n{secret}\nnot base64 !!\n"),
    )
    .unwrap();
    let missing = dir.path().join("missing.pem");

    let cases: [(&PathBuf, &PathBuf); 4] = [
        (&good.cert, &garbage),
        (&garbage, &good.key),
        (&good.cert, &other.key),
        (&good.cert, &missing),
    ];
    for (cert, key) in cases {
        let message = match aurora::tls::load_acceptor(cert, key) {
            Ok(_) => panic!("accepted {} with {}", cert.display(), key.display()),
            Err(err) => format!("{err:#}"),
        };
        assert!(!message.contains(secret), "{message}");
        assert!(!message.contains("BEGIN"), "{message}");
    }

    // The binary stops at start-up and says so.
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_aurora"))
        .arg("--db")
        .arg(dir.path().join("x.db"))
        .args(["--port", "0", "--tls-cert"])
        .arg(&good.cert)
        .arg("--tls-key")
        .arg(&garbage)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("garbage.pem"), "{stderr}");
    assert!(!stderr.contains(secret), "{stderr}");

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_aurora"))
        .args(["--tls-cert"])
        .arg(&good.cert)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("together"));
}

// ---- cookies and headers ----

#[tokio::test]
async fn an_https_public_url_alone_makes_cookies_secure_and_plain_http_keeps_them_as_before() {
    let config = |url: Option<&str>| {
        let config = aurora::config::Config {
            public_url: url.map(str::to_string),
            ..aurora::config::Config::default()
        };
        Security::from_config(&config).unwrap().settings
    };
    assert!(config(Some("https://tracker.example")).secure_cookies);
    assert!(!config(Some("https://tracker.example")).hsts);
    assert!(!config(Some("http://tracker.example")).secure_cookies);
    assert!(!config(None).secure_cookies);

    let server = Server::start(Settings {
        secure_cookies: true,
        ..Settings::default()
    })
    .await;
    server.setup().await;
    let reply = server.sign_in("Ada", PASSWORD, &[]).await;
    let set = reply.header("set-cookie").unwrap();
    assert!(set.starts_with("__Host-aurora_session="), "{set}");
    assert!(set.contains("; Secure") && set.contains("HttpOnly") && set.contains("SameSite=Lax"));
    assert!(reply.header("strict-transport-security").is_none());
    server.finish().await;

    let server = Server::start(Settings::default()).await;
    server.setup().await;
    let reply = server.sign_in("Ada", PASSWORD, &[]).await;
    let set = reply.header("set-cookie").unwrap();
    assert!(set.starts_with("aurora_session="), "{set}");
    assert!(!set.contains("Secure") && !set.contains("__Host"), "{set}");
    server.finish().await;
}

#[tokio::test]
async fn a_stored_https_address_makes_new_cookies_secure_without_a_restart() {
    let owner = aurora_store::auth::Principal {
        user_id: 1,
        role: aurora_store::auth::Role::Owner,
        scope: aurora_store::auth::Scope::Write,
    };
    let server = Server::start(Settings::default()).await;
    server.setup().await;
    let cookie = |reply: &Reply| reply.header("set-cookie").unwrap().to_string();

    server
        .store
        .set_public_url(owner, Some("https://tracker.example".into()), None)
        .await
        .unwrap();
    let set = cookie(&server.sign_in("Ada", PASSWORD, &[]).await);
    assert!(set.starts_with("__Host-aurora_session="), "{set}");
    assert!(set.contains("; Secure"), "{set}");

    server
        .store
        .set_public_url(owner, None, None)
        .await
        .unwrap();
    let set = cookie(&server.sign_in("Ada", PASSWORD, &[]).await);
    assert!(set.starts_with("aurora_session="), "{set}");
    assert!(!set.contains("Secure"), "{set}");
    server.finish().await;
}

#[tokio::test]
async fn pages_carry_security_headers_and_hsts_only_with_tls() {
    let plain = Server::start(Settings::default()).await;
    let page = plain.send("GET", "/sign-in", &[], None).await;
    assert!(page.status == 200 || page.status == 303, "{}", page.head);
    assert_eq!(page.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(page.header("referrer-policy"), Some("same-origin"));
    assert_eq!(page.header("x-frame-options"), Some("DENY"));
    assert!(
        page.header("content-security-policy")
            .is_some_and(|csp| csp.contains("frame-ancestors 'none'"))
    );
    assert!(page.header("strict-transport-security").is_none());
    plain.finish().await;

    let cert = certificate();
    let tls = Server::start_tls(Settings::default(), &cert).await;
    let page = tls.send("GET", "/sign-in", &[], None).await;
    assert_eq!(page.header("x-content-type-options"), Some("nosniff"));
    assert!(
        page.header("strict-transport-security")
            .is_some_and(|v| v.starts_with("max-age="))
    );
    tls.finish().await;
}

// ---- rate limits ----

#[tokio::test]
async fn failed_sign_ins_lock_the_user_name_with_429_and_unknown_names_answer_the_same() {
    let server = Server::start(Settings {
        limits: Limits {
            signin_per_user: 3,
            signin_per_address: 0,
            ..limits_off()
        },
        ..Settings::default()
    })
    .await;
    server.setup().await;

    let mut answers = Vec::new();
    for name in ["Ada", "nobody"] {
        for _ in 0..3 {
            let reply = server.sign_in(name, "wrong password", &[]).await;
            assert_eq!(reply.status, 401, "{}", reply.body);
            answers.push(reply.body.clone());
        }
        let locked = server.sign_in(name, "wrong password", &[]).await;
        assert_eq!(locked.status, 429, "{}", locked.body);
        let wait: u64 = locked.header("retry-after").unwrap().parse().unwrap();
        assert!((1..=15 * 60 + 1).contains(&wait), "{wait}");
        answers.push(locked.body.clone());
    }
    // Known and unknown names get byte-identical answers at every step.
    assert_eq!(answers[..4], answers[4..]);

    // The right password does not get past the lock, and another name is unaffected.
    let locked = server.sign_in("ada", PASSWORD, &[]).await;
    assert_eq!(locked.status, 429);
    assert_eq!(server.sign_in("Bob", "x", &[]).await.status, 401);
    server.finish().await;
}

#[tokio::test]
async fn failed_sign_ins_lock_the_address_and_a_success_does_not_reset_it() {
    let server = Server::start(Settings {
        limits: Limits {
            signin_per_user: 0,
            signin_per_address: 4,
            ..limits_off()
        },
        ..Settings::default()
    })
    .await;
    server.setup().await;
    for n in 0..4 {
        let reply = server.sign_in(&format!("user{n}"), "wrong", &[]).await;
        assert_eq!(reply.status, 401);
        // A success in between must not clear the address's failures.
        if n == 1 {
            assert_eq!(server.sign_in("Ada", PASSWORD, &[]).await.status, 200);
        }
    }
    let locked = server.sign_in("Ada", PASSWORD, &[]).await;
    assert_eq!(locked.status, 429, "{}", locked.body);
    assert!(locked.header("retry-after").is_some());
    server.finish().await;
}

#[tokio::test]
async fn the_html_sign_in_form_is_limited_too() {
    let server = Server::start(Settings {
        limits: Limits {
            signin_per_user: 2,
            ..limits_off()
        },
        ..Settings::default()
    })
    .await;
    server.setup().await;
    let form = |password: &str| {
        let body = format!("name=Ada&password={password}");
        async move {
            let mut stream = TcpStream::connect(server.addr).await.unwrap();
            let request = format!(
                "POST /sign-in HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
                 Origin: http://localhost\r\n\
                 Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut raw = String::new();
            stream.read_to_string(&mut raw).await.unwrap();
            raw
        }
    };
    assert!(form("bad").await.starts_with("HTTP/1.1 401"));
    assert!(form("bad").await.starts_with("HTTP/1.1 401"));
    let locked = form(PASSWORD).await;
    assert!(locked.starts_with("HTTP/1.1 429"), "{locked}");
    assert!(locked.to_ascii_lowercase().contains("retry-after:"));
    server.finish().await;
}

#[tokio::test]
async fn api_calls_are_limited_per_key_and_per_anonymous_address() {
    let server = Server::start(Settings {
        limits: Limits {
            api_per_key: 5,
            api_per_address: 3,
            ..limits_off()
        },
        ..Settings::default()
    })
    .await;
    // Setup and sign-in are not counted as API calls; the first key comes from a session.
    server.setup().await;
    let cookie = cookie_pair(&server.sign_in("Ada", PASSWORD, &[]).await);
    let made = server
        .api(
            "POST",
            "/keys",
            &[("Cookie", cookie.as_str()), CSRF],
            Some(json!({"name": "k1"})),
        )
        .await;
    assert_eq!(made.status, 201, "{}", made.body);
    let key = made.json()["key"].as_str().unwrap().to_string();
    let bearer = format!("Bearer {key}");

    for _ in 0..5 {
        let ok = server
            .api(
                "GET",
                "/projects",
                &[("Authorization", bearer.as_str())],
                None,
            )
            .await;
        assert_eq!(ok.status, 200, "{}", ok.body);
    }
    let limited = server
        .api(
            "GET",
            "/projects",
            &[("Authorization", bearer.as_str())],
            None,
        )
        .await;
    assert_eq!(limited.status, 429, "{}", limited.body);
    assert!(
        limited
            .header("retry-after")
            .unwrap()
            .parse::<u64>()
            .unwrap()
            >= 1
    );

    // The key's allowance is its own: the session user and an anonymous caller are not affected.
    let session = server
        .api("GET", "/auth/me", &[("Cookie", cookie.as_str())], None)
        .await;
    assert_eq!(session.status, 200);

    for _ in 0..3 {
        let anonymous = server.api("GET", "/projects", &[], None).await;
        assert_eq!(anonymous.status, 401);
    }
    let throttled = server.api("GET", "/projects", &[], None).await;
    assert_eq!(throttled.status, 429, "{}", throttled.body);
    assert!(throttled.header("retry-after").is_some());
    // Bad keys count against the address as well.
    let bad = server
        .api(
            "GET",
            "/projects",
            &[("Authorization", "Bearer aur_nope")],
            None,
        )
        .await;
    assert_eq!(bad.status, 429);
    server.finish().await;
}

#[tokio::test]
async fn forwarded_for_counts_only_when_the_proxy_is_trusted() {
    for trust_proxy in [false, true] {
        let server = Server::start(Settings {
            trust_proxy,
            limits: Limits {
                signin_per_address: 2,
                ..limits_off()
            },
            ..Settings::default()
        })
        .await;
        server.setup().await;
        let mut statuses = Vec::new();
        for n in 0..4 {
            let forwarded = format!("203.0.113.{n}");
            let reply = server
                .sign_in("Ada", "wrong", &[("X-Forwarded-For", forwarded.as_str())])
                .await;
            statuses.push(reply.status);
        }
        if trust_proxy {
            // Each forwarded address has its own count.
            assert_eq!(statuses, [401, 401, 401, 401]);
        } else {
            // The header is ignored: one peer, locked after two failures.
            assert_eq!(statuses, [401, 401, 429, 429]);
        }
        server.finish().await;
    }
}

// ---- secrets ----

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn no_secret_reaches_a_log_line_or_an_event() {
    let logs = LogBuffer::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    // Thread-local: the server runs on this test's current-thread runtime.
    let _guard = tracing::subscriber::set_default(subscriber);

    let server = Server::start(Settings {
        limits: Limits {
            signin_per_user: 2,
            api_per_key: 4,
            api_per_address: 0,
            signin_per_address: 0,
        },
        ..Settings::default()
    })
    .await;
    let wrong = "wrong-password-0xDEADBEEF";
    server.setup().await;
    let signed_in = server.sign_in("Ada", PASSWORD, &[]).await;
    let cookie = cookie_pair(&signed_in);
    let session_token = cookie.split_once('=').unwrap().1.to_string();

    let made = server
        .api(
            "POST",
            "/keys",
            &[
                ("Cookie", cookie.as_str()),
                CSRF,
                ("Idempotency-Key", "create-key-1"),
            ],
            Some(json!({"name": "ci"})),
        )
        .await;
    assert_eq!(made.status, 201, "{}", made.body);
    let made = made.json();
    let first_key = made["key"].as_str().unwrap().to_string();
    let key_id = made["id"].as_i64().unwrap();
    let rotated = server
        .api(
            "POST",
            &format!("/keys/{key_id}/rotate"),
            &[
                ("Cookie", cookie.as_str()),
                CSRF,
                ("Idempotency-Key", "rotate-key-1"),
            ],
            None,
        )
        .await;
    assert_eq!(rotated.status, 200, "{}", rotated.body);
    let second_key = rotated.json()["key"].as_str().unwrap().to_string();
    assert_ne!(first_key, second_key);

    // Failures, a lock, a rejected key and a key that goes over its allowance.
    for _ in 0..3 {
        server.sign_in("Ada", wrong, &[]).await;
    }
    let bearer = format!("Bearer {second_key}");
    let mut limited = false;
    for _ in 0..8 {
        let reply = server
            .api(
                "GET",
                "/projects",
                &[("Authorization", bearer.as_str())],
                None,
            )
            .await;
        limited |= reply.status == 429;
    }
    assert!(limited, "the key never hit its limit");
    let old = format!("Bearer {first_key}");
    server
        .api("GET", "/projects", &[("Authorization", old.as_str())], None)
        .await;

    let stored = server
        .store
        .read(|c| {
            let mut text = String::new();
            let mut events = c.prepare("SELECT kind || payload_json FROM event")?;
            for row in events.query_map([], |row| row.get::<_, String>(0))? {
                text.push_str(&row?);
            }
            let mut requests = c.prepare("SELECT COALESCE(response_body, '') FROM request_log")?;
            for row in requests.query_map([], |row| row.get::<_, String>(0))? {
                text.push_str(&row?);
            }
            Ok(text)
        })
        .await
        .unwrap();
    assert!(
        stored.contains("key"),
        "the event log looks empty: {stored}"
    );
    server.finish().await;

    let logged =
        String::from_utf8_lossy(&logs.0.lock().unwrap_or_else(|p| p.into_inner())).into_owned();
    let first_key_body = first_key
        .strip_prefix("aur_")
        .unwrap_or(&first_key)
        .to_string();
    for (what, secret) in [
        ("password", PASSWORD),
        ("wrong password", wrong),
        ("session token", session_token.as_str()),
        ("first key", first_key.as_str()),
        ("first key body", first_key_body.as_str()),
        ("rotated key", second_key.as_str()),
    ] {
        assert!(!logged.contains(secret), "{what} is in the log:\n{logged}");
        // The request log keeps a response body only for requests without secrets.
        assert!(
            !stored.contains(secret),
            "{what} is in the event log or request log"
        );
    }
}
