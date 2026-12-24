//! The theme a person chose: the form on `/appearance`, the `data-theme` the
//! server writes (stored choice, else the cookie, else `auto`), and the rules
//! that keep the animated theme cheap and still for reduced motion.

use std::net::SocketAddr;
use std::time::Duration;

use aurora_store::Store;
use aurora_store::preferences::{self, Accent, Theme};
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
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// The value of `data-theme` on the `html` element.
    fn theme(&self) -> &str {
        self.body
            .split_once("<html lang=\"en\"")
            .and_then(|(_, rest)| rest.split_once(" data-theme=\""))
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(theme, _)| theme)
            .unwrap_or_else(|| panic!("no theme on the page: {}", self.body))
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
        .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string()))
        .collect();
    Resp {
        status,
        headers,
        body: body.to_string(),
    }
}

struct Server {
    addr: SocketAddr,
    /// The owner's session.
    cookie: String,
    store: Store,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<anyhow::Result<()>>>,
    _dir: tempfile::TempDir,
}

impl Server {
    /// A server with the owner signed in through the setup form.
    async fn start() -> Server {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let kept = store.clone();
        let task = tokio::spawn(aurora::serve(
            listener,
            store,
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
            .and_then(|v| v.split(';').next())
            .unwrap()
            .to_string();
        Server {
            addr,
            cookie,
            store: kept,
            stop: Some(stop),
            task: Some(task),
            _dir: dir,
        }
    }

    async fn get(&self, path: &str, cookie: &str) -> Resp {
        send(self.addr, "GET", path, &[("Cookie", cookie)], "").await
    }

    /// A plain form post as a browser without the script sends it.
    async fn post(&self, cookie: &str, origin: Option<&str>, body: &str) -> Resp {
        let mut headers = vec![
            ("Cookie", cookie),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ];
        if let Some(origin) = origin {
            headers.push(("Origin", origin));
        }
        send(self.addr, "POST", "/appearance", &headers, body).await
    }

    async fn choose(&self, cookie: &str, body: &str) -> Resp {
        self.post(cookie, Some("http://localhost"), body).await
    }

    /// Nothing creates a member yet, so one is seeded with a live session.
    async fn member_cookie(&self) -> String {
        let token = self
            .store
            .write(|tx| {
                tx.execute(
                    "INSERT INTO user (name, kind, role) VALUES ('mia', 'human', 'member')",
                    [],
                )?;
                let member = tx.last_insert_rowid();
                Ok(aurora_store::auth::open_session(tx, aurora_store::now_millis(), member)?.token)
            })
            .await
            .unwrap();
        format!("aurora_session={token}")
    }

    async fn changes(&self) -> i64 {
        self.store
            .read(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM event WHERE kind = 'user.preference_changed'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .await
            .unwrap()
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

#[tokio::test]
async fn the_default_is_auto_and_signed_out_pages_follow_the_cookie() {
    let server = Server::start().await;
    let old = server.get("/appearance", &server.cookie).await;
    assert_eq!(old.status, 303);
    assert_eq!(old.header("location"), Some("/settings/appearance"));
    let page = server.get("/settings/appearance", &server.cookie).await;
    assert_eq!(page.status, 200);
    // The full-page northern lights are there to preview Aurora before saving.
    assert!(page.body.contains("aurora-sky aurora-sky-page"));
    assert_eq!(page.theme(), "auto");
    assert!(!page.body.contains("aurora-line"), "off by default");
    assert!(page.body.contains(r#"content="light dark""#));

    let anonymous = server.get("/sign-in", "").await;
    assert_eq!(anonymous.theme(), "auto");
    for (name, scheme) in [("light", "light"), ("dark", "dark"), ("aurora", "dark")] {
        let page = server
            .get("/sign-in", &format!("aurora_theme={name}"))
            .await;
        assert_eq!(page.theme(), name);
        assert!(
            page.body
                .contains(&format!(r#"name="color-scheme" content="{scheme}""#))
        );
        assert_eq!(page.body.contains("aurora-line"), name == "aurora");
    }
    let bad = server.get("/sign-in", "aurora_theme=neon").await;
    assert_eq!(bad.theme(), "auto");

    // A signed-in person's page follows their own choice, not the browser's
    // cookie.
    let both = format!("{}; aurora_theme=aurora", server.cookie);
    assert_eq!(server.get("/dashboard", &both).await.theme(), "auto");
    server.shutdown().await;
}

#[tokio::test]
async fn the_form_saves_without_the_script_and_every_page_follows() {
    let server = Server::start().await;
    let form = server.get("/settings/appearance", &server.cookie).await;
    for part in [
        r#"<form method="post" action="/appearance""#,
        "<fieldset",
        "<legend>Theme",
        r#"name="request_id""#,
        r#"<label class="theme-card surface-card" for="theme-aurora">"#,
        r#"id="theme-auto-hint""#,
        "moves slowly",
        "reduce motion",
        r#"<button class="btn" type="submit">Save</button>"#,
        r#"<button class="btn" data-variant="outline" type="reset">Cancel</button>"#,
        r#"href="/settings/appearance""#,
        r#"class="appearance-layout""#,
        r#"id="appearance-preview-heading">Live preview"#,
        r#"class="aurora-sparkles" aria-hidden="true" data-sparkle-field"#,
        r#"data-northern-lights aria-hidden="true""#,
        "Animate northern lights and sparkles even when your system asks to reduce motion",
    ] {
        assert!(form.body.contains(part), "{part}: {}", form.body);
    }
    // Four themes (Graphite is drawn as Dark and not offered) and six accents
    // as radios; no glass switch.
    assert_eq!(form.body.matches(r#"type="radio""#).count(), 10);
    assert!(!form.body.contains("glass"));
    assert!(!form.body.contains("theme-graphite"));
    assert_eq!(
        form.body.matches(r#"<svg class="theme-picture""#).count(),
        4
    );
    for name in ["Iris", "Ember", "Lime", "Sky", "Rose", "Neutral"] {
        let visible = format!("<span>{name}</span>");
        assert!(form.body.contains(&visible), "{name}");
    }
    assert!(!form.body.contains(" style="));
    // What the script's preview reads.
    assert!(form.body.contains("data-appearance"));
    for (theme, scheme) in [
        ("auto", "light dark"),
        ("light", "light"),
        ("dark", "dark"),
        ("aurora", "dark"),
    ] {
        let radio = form
            .body
            .split("<input ")
            .find(|input| input.contains(&format!(r#"id="theme-{theme}""#)))
            .and_then(|input| input.split('>').next())
            .unwrap();
        assert!(
            radio.contains(&format!(r#"data-scheme="{scheme}""#)),
            "{radio}"
        );
    }
    assert_eq!(form.body.matches("<h1").count(), 1);

    let saved = server
        .choose(&server.cookie, "theme=aurora&request_id=appearance-a")
        .await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    assert_eq!(
        saved.header("location"),
        Some("/settings/appearance?done=saved")
    );
    let cookie = saved.header("set-cookie").unwrap();
    assert!(
        cookie.starts_with("aurora_theme=aurora; Path=/;"),
        "{cookie}"
    );
    assert!(cookie.contains("SameSite=Lax"), "{cookie}");

    let after = server
        .get("/settings/appearance?done=saved", &server.cookie)
        .await;
    assert!(after.body.contains("Your appearance was saved."));
    let checked = after
        .body
        .split("<input ")
        .find(|input| input.contains(r#"value="aurora""#))
        .unwrap();
    assert!(
        checked.split('>').next().unwrap().contains("checked"),
        "{checked}"
    );
    for path in [
        "/?list=1",
        "/dashboard",
        "/dashboards",
        "/settings/agents",
        "/search?q=x",
        "/settings/appearance",
        // A page that could not be found is still drawn in the person's theme.
        "/p/NONE",
    ] {
        let page = server.get(path, &server.cookie).await;
        assert_eq!(page.theme(), "aurora", "{path}");
        assert_eq!(page.body.matches("aurora-line").count(), 1, "{path}");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn a_repeated_form_changes_nothing_and_each_person_has_their_own_theme() {
    let server = Server::start().await;
    let owner = server.cookie.clone();
    let first = "theme=dark&request_id=appearance-one";
    assert_eq!(server.choose(&owner, first).await.status, 303);
    assert_eq!(
        server
            .choose(&owner, "theme=light&request_id=appearance-two")
            .await
            .status,
        303
    );
    let again = server.choose(&owner, first).await;
    assert_eq!(again.status, 303);
    assert!(
        again
            .header("set-cookie")
            .unwrap()
            .starts_with("aurora_theme=light;"),
        "the cookie follows what is stored"
    );
    assert_eq!(
        server.get("/settings/appearance", &owner).await.theme(),
        "light"
    );
    assert_eq!(server.changes().await, 2);
    // The same id with something else is refused.
    let other = server
        .choose(&owner, "theme=aurora&request_id=appearance-one")
        .await;
    assert_eq!(other.status, 422, "{}", other.body);
    assert!(other.body.contains("request id was already used"));
    assert!(!other.body.contains("error-summary"), "not about a field");

    let member = server.member_cookie().await;
    assert_eq!(
        server.get("/settings/appearance", &member).await.theme(),
        "auto"
    );
    assert_eq!(
        server
            .choose(&member, "theme=aurora&request_id=appearance-one")
            .await
            .status,
        303
    );
    assert_eq!(
        server.get("/settings/appearance", &member).await.theme(),
        "aurora"
    );
    assert_eq!(
        server.get("/settings/appearance", &owner).await.theme(),
        "light"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn bad_values_other_sites_and_signed_out_posts_change_nothing() {
    let server = Server::start().await;
    let owner = server.cookie.clone();
    for body in [
        "theme=neon&request_id=appearance-bad",
        "request_id=appearance-none",
        "theme=",
    ] {
        let resp = server.choose(&owner, body).await;
        assert_eq!(resp.status, 422, "{body}: {}", resp.body);
        assert!(resp.body.contains("error-summary"), "{body}");
        assert!(resp.body.contains(r##"href="#theme-auto""##), "{body}");
        assert!(resp.body.contains(r#"id="theme-error""#), "{body}");
        assert!(resp.header("set-cookie").is_none(), "{body}");
    }
    for origin in [None, Some("http://elsewhere.example")] {
        let resp = server.post(&owner, origin, "theme=dark").await;
        assert_eq!(resp.status, 403, "{origin:?}");
    }
    let signed_out = server.choose("", "theme=dark").await;
    assert_ne!(signed_out.status, 200);
    assert!(signed_out.header("set-cookie").is_none());

    let stored = server
        .store
        .read(|c| preferences::theme(c, 1))
        .await
        .unwrap();
    assert_eq!(stored, Theme::Auto);
    assert_eq!(server.changes().await, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn every_theme_and_accent_can_be_chosen_and_stays_after_signing_out() {
    let server = Server::start().await;
    let owner = server.cookie.clone();
    for theme in Theme::ALL {
        for accent in Accent::ALL {
            let dark = matches!(theme, Theme::Dark | Theme::Aurora | Theme::Graphite);
            let (theme, accent) = (theme.as_str(), accent.as_str());
            let body = format!("theme={theme}&accent={accent}&request_id=look-{theme}-{accent}");
            let saved = server.choose(&owner, &body).await;
            assert_eq!(saved.status, 303, "{body}: {}", saved.body);
            let cookies = saved
                .headers
                .iter()
                .filter(|(name, _)| name == "set-cookie")
                .filter_map(|(_, value)| value.split(';').next())
                .collect::<Vec<_>>();
            assert_eq!(
                cookies,
                [
                    format!("aurora_theme={theme}"),
                    format!("aurora_accent={accent}"),
                ]
            );
            // The library's own dark colours hang on the `dark` class.
            let class = if dark { r#" class="dark""# } else { "" };
            let expected =
                format!(r#"<html lang="en"{class} data-theme="{theme}" data-accent="{accent}">"#);
            let page = server.get("/settings/appearance", &owner).await;
            assert!(page.body.contains(&expected), "{expected}");
            // Signed out, the browser's cookies give the same page.
            let signed_out = server.get("/sign-in", &cookies.join("; ")).await;
            assert!(signed_out.body.contains(&expected), "{expected}");
        }
    }

    // A form that names only the theme keeps the rest.
    let body = "theme=light&request_id=look-theme-only";
    assert_eq!(server.choose(&owner, body).await.status, 303);
    let stored = server
        .store
        .read(|c| preferences::appearance(c, 1))
        .await
        .unwrap();
    assert_eq!(stored.theme, Theme::Light);
    assert_eq!(stored.accent, Accent::Pearl);

    // The same id with another accent is refused.
    let body = "theme=light&accent=sky&request_id=look-theme-only";
    assert_eq!(server.choose(&owner, body).await.status, 422);

    let changes = server.changes().await;
    for (field, body) in [("accent-iris", "theme=dark&accent=neon")] {
        let resp = server.choose(&owner, body).await;
        assert_eq!(resp.status, 422, "{body}: {}", resp.body);
        assert!(
            resp.body.contains(&format!(r##"href="#{field}""##)),
            "{body}"
        );
        assert!(resp.header("set-cookie").is_none(), "{body}");
    }
    assert_eq!(server.changes().await, changes);
    server.shutdown().await;
}

// ---- the stylesheet ----

const CSS: &str = include_str!("../assets/app.css");
const SCRIPT: &str = include_str!("../assets/app.js");

struct Rule {
    /// The at-rules around it, outermost first.
    within: Vec<String>,
    selector: String,
    declarations: Vec<(String, String)>,
}

fn rules(css: &str) -> Vec<Rule> {
    let mut plain = String::new();
    let mut rest = css;
    while let Some((before, after)) = rest.split_once("/*") {
        plain.push_str(before);
        rest = after.split_once("*/").expect("comment closes").1;
    }
    plain.push_str(rest);

    let mut open: Vec<String> = Vec::new();
    let mut out = Vec::new();
    let mut text = String::new();
    for c in plain.chars() {
        match c {
            '{' => {
                open.push(text.trim().to_string());
                text.clear();
            }
            '}' => {
                let selector = open.pop().expect("balanced braces");
                let declarations: Vec<_> = text
                    .split(';')
                    .filter_map(|d| d.split_once(':'))
                    .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                    .collect();
                if !declarations.is_empty() {
                    out.push(Rule {
                        // Cascade layers order rules; they are not conditions.
                        within: open
                            .iter()
                            .filter(|w| !w.starts_with("@layer"))
                            .cloned()
                            .collect(),
                        selector,
                        declarations,
                    });
                }
                text.clear();
            }
            c => text.push(c),
        }
    }
    assert!(open.is_empty(), "balanced braces");
    out
}

fn aurora_block() -> &'static str {
    let (_, rest) = CSS.split_once("/* ---- aurora theme ---- */").unwrap();
    rest.split_once("/* ---- end aurora theme ---- */")
        .unwrap()
        .0
}

#[test]
fn only_cheap_properties_are_animated_and_only_the_known_marks() {
    assert_eq!(CSS.matches("@keyframes").count(), 4);
    let block = rules(aurora_block());
    let every = rules(CSS);
    let frames: Vec<_> = every
        .iter()
        .filter(|r| r.within.iter().any(|w| w.starts_with("@keyframes")))
        .collect();
    assert!(!frames.is_empty());
    for frame in frames {
        for (property, _) in &frame.declarations {
            assert!(
                ["transform", "opacity", "background-position"].contains(&property.as_str()),
                "{property} is animated"
            );
        }
    }

    let moving: Vec<_> = rules(CSS)
        .into_iter()
        .filter(|r| {
            r.declarations
                .iter()
                .any(|(k, v)| (k == "animation" || k == "animation-name") && v != "none")
        })
        .collect();
    assert_eq!(
        moving
            .iter()
            .flat_map(|r| r.selector.split(',').map(str::trim))
            .collect::<Vec<_>>(),
        [
            ".work-dot::after",
            ".work-spin",
            ":root[data-theme=\"aurora\"] .aurora-line::before",
            ".aurora-spark"
        ]
    );
    // The marks of a running card move only where motion is wanted.
    for rule in &moving[..2] {
        assert_eq!(
            rule.within,
            ["@media (prefers-reduced-motion: no-preference)"],
            "{}",
            rule.selector
        );
    }
    for rule in &block {
        for (property, _) in &rule.declarations {
            assert!(
                property != "will-change" && !property.starts_with("transition"),
                "{}: {property}",
                rule.selector
            );
        }
    }
    // No script drives the line: the preview only puts it there or takes it away.
    assert_eq!(
        SCRIPT.matches("aurora-").count(),
        SCRIPT.matches("aurora-line").count()
    );
    let preview = preview_script();
    for repeating in ["setTimeout", "setInterval", "requestAnimationFrame"] {
        assert!(!preview.contains(repeating), "{repeating}");
    }
    // Only the preview sets the theme.
    assert_eq!(SCRIPT.matches("setAttribute('data-theme'").count(), 1);
    assert!(preview.contains("setAttribute('data-theme', input.value)"));
}

/// The part of the script that previews a choice on the Appearance page.
fn preview_script() -> &'static str {
    let (_, rest) = SCRIPT
        .split_once("// ---- appearance: the preview ----")
        .unwrap();
    rest.split_once("// ---- canvases:").unwrap().0
}

#[test]
fn the_theme_wave_runs_once_and_only_where_it_is_wanted_and_supported() {
    let preview = preview_script();
    // The script animates two things, each for one run: the new page's clip,
    // and a card on its way to a new place.
    assert_eq!(SCRIPT.matches(".animate(").count(), 2);
    assert_eq!(preview.matches(".animate(").count(), 1);
    let (_, slide) = SCRIPT.split_once("function slideCards(").unwrap();
    let (before_slide, _) = slide.split_once(".animate(").unwrap();
    assert!(before_slide.contains("(prefers-reduced-motion: reduce)').matches) { return; }"));
    assert!(!SCRIPT.contains("iterations"));
    assert!(preview.contains("{ clipPath: waveSteps("));
    assert!(preview.contains("pseudoElement: '::view-transition-new(root)'"));
    // Cancel is a reset button, and takes the same road back.
    assert!(preview.contains("form.addEventListener('reset'"));
    assert!(preview.contains("changeTheme(theme, at)"));

    // Reduced motion or a missing feature changes the theme with no transition.
    let (before, _) = preview.split_once("document.startViewTransition(").unwrap();
    for check in [
        "(prefers-reduced-motion: reduce)",
        "!document.startViewTransition",
        "CSS.supports('clip-path'",
        "showTheme(input);\n        return;",
    ] {
        assert!(before.replace('\r', "").contains(check), "{check}");
    }

    // Nothing the content security policy would have to allow.
    for inline in [".style", "'style'", "innerHTML", "cssText", "insertRule"] {
        assert!(!preview.contains(inline), "{inline}");
    }

    // The stylesheet changes the browser's transition only during the wave.
    let transition: Vec<_> = rules(CSS)
        .into_iter()
        .filter(|r| r.selector.contains("::view-transition"))
        .collect();
    assert!(!transition.is_empty());
    for rule in transition {
        for selector in rule.selector.split(',') {
            assert!(
                selector.trim().starts_with(":root.theme-wave::"),
                "{selector}"
            );
        }
    }
}

#[test]
fn the_sidebar_is_solid_and_the_page_has_no_glow() {
    assert!(!preview_script().contains("glass"));
    // Only the page behind a window is blurred.
    assert!(rules(CSS).iter().all(|r| !r.selector.contains("data-glass")
        && (r.selector == "dialog.window::backdrop" || !uses(r, "backdrop-filter"))));
    assert!(!CSS.contains("glow"));
    // The sidebar is drawn in the library's own sidebar colours.
    let rail = rules(CSS)
        .into_iter()
        .find(|r| r.selector == ".rail")
        .unwrap();
    for (property, value) in [
        ("background", "var(--sidebar)"),
        ("border-right", "1px solid var(--sidebar-border)"),
    ] {
        assert!(
            rail.declarations
                .contains(&(property.to_string(), value.to_string())),
            "{property}"
        );
    }
}

/// The library's own variables decide the look: the stylesheet does not set its
/// colour variables again, except the dark set under the system's setting (a
/// copy, tested below) and the accent's `--primary` and `--ring`.
#[test]
fn the_stylesheet_does_not_override_the_libraries_colours() {
    let owned = [
        "--background",
        "--foreground",
        "--card",
        "--popover",
        "--muted",
        "--muted-foreground",
        "--border",
        "--input",
        "--secondary",
        "--accent",
        "--destructive",
        "--radius",
        "--sidebar",
    ];
    let mut at_root = Vec::new();
    for rule in rules(CSS) {
        // The two allowed places: the copied dark set, and the one grey that is
        // darkened for contrast.
        let in_auto_dark = rule.selector == ":root[data-theme=\"auto\"]"
            || (rule.selector == ":root:not(.dark)"
                && rule.declarations.len() == 1
                && rule.declarations[0].0 == "--muted-foreground");
        for (property, _) in &rule.declarations {
            if owned.contains(&property.as_str()) && !in_auto_dark {
                at_root.push(format!("{} sets {property}", rule.selector));
            }
        }
    }
    assert!(at_root.is_empty(), "{}", at_root.join("\n"));
}

fn uses(rule: &Rule, property: &str) -> bool {
    rule.declarations.iter().any(|(k, _)| k == property)
}

#[test]
fn every_transition_is_off_under_reduced_motion() {
    let wanted = "@media (prefers-reduced-motion: no-preference)";
    // The `reduce` block names transitions only to cut them short.
    let moving: Vec<_> = rules(CSS)
        .into_iter()
        .filter(|r| r.within != ["@media (prefers-reduced-motion: reduce)"])
        .filter(|r| {
            r.declarations
                .iter()
                .any(|(k, _)| k.starts_with("transition") || k == "translate" || k == "scale")
        })
        .collect();
    assert!(!moving.is_empty());
    for rule in &moving {
        assert!(
            rule.within.first().is_some_and(|w| w == wanted),
            "{} moves outside the motion block",
            rule.selector
        );
    }
    // The overlays and the things that are pressed are among them.
    for selector in [
        ".command-search::backdrop",
        ".command-search",
        ".user-menu .menu",
        ".toast",
        ".card:has(.card-link:active)",
        ".accent-choice:active",
        ".accent-choice::after",
        ".switch input::before",
        ".dash-figure",
        ".dash-chart rect",
    ] {
        assert!(
            moving.iter().any(|r| r.selector.contains(selector)),
            "{selector}"
        );
    }
}

#[test]
fn reduced_motion_removes_the_animation() {
    let block = rules(aurora_block());
    for (index, rule) in block.iter().enumerate().filter(|(_, r)| {
        r.declarations
            .iter()
            .any(|(k, v)| k == "animation" && v != "none")
    }) {
        let selector = if rule.selector == ".aurora-spark" {
            r#":root:not([data-sparkle-motion="on"]) .aurora-spark"#
        } else {
            &rule.selector
        };
        assert!(
            block[index + 1..].iter().any(|r| {
                r.within == ["@media (prefers-reduced-motion: reduce)"]
                    && r.selector == selector
                    && r.declarations
                        .iter()
                        .any(|(k, v)| k == "animation" && v == "none")
            }),
            "{} needs a later reduced-motion override",
            rule.selector
        );
    }
}

#[test]
fn the_gradient_decorates_and_never_carries_text() {
    for rule in rules(CSS) {
        if rule
            .declarations
            .iter()
            .any(|(_, v)| v.contains("gradient("))
        {
            let selector = rule.selector.as_str();
            // The glow: an empty box of its own, behind everything and never in
            // the way. Words do pass over it; `contrast.rs` checks them there.
            if selector == ".app::before" {
                for (property, value) in [
                    ("content", "\"\""),
                    ("position", "fixed"),
                    ("z-index", "-1"),
                    ("pointer-events", "none"),
                ] {
                    assert!(
                        rule.declarations
                            .contains(&(property.to_string(), value.to_string())),
                        "the glow needs {property}: {value}"
                    );
                }
                continue;
            }
            assert!(
                selector.ends_with(".aurora-line::before")
                    || selector.ends_with("::-webkit-progress-value")
                    || selector.ends_with("::-moz-progress-bar")
                    // A border only.
                    || rule.declarations.iter().all(|(k, v)| {
                        !v.contains("gradient(") || k == "border-image"
                    }),
                "{selector} paints a gradient"
            );
        }
    }
}
