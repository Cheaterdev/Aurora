//! Tool checks with stub programs: found, missing, broken, timed out, the
//! owner's program, a custom tool, the install folders, and that the checks
//! start nothing but themselves and leave sign-in files alone.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use aurora_worker::tools::{self, CustomTool, Found, Probe, Status, Wanted};

fn stub_tool() -> PathBuf {
    let worker = PathBuf::from(env!("CARGO_BIN_EXE_aurora-worker"));
    let name = format!("stub_tool{}", std::env::consts::EXE_SUFFIX);
    let path = worker.parent().unwrap().join("examples").join(name);
    assert!(
        path.exists(),
        "build the examples first: {}",
        path.display()
    );
    path
}

/// Puts the stub in `dir` as `name`, doing what `mode` says.
fn install(dir: &Path, name: &str, mode: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(stub_tool(), &path).unwrap();
    std::fs::write(dir.join(format!("{name}.mode")), mode).unwrap();
    path
}

/// What the stub `name` in `dir` was started with, one entry per start.
fn calls(dir: &Path, name: &str) -> Vec<String> {
    std::fs::read_to_string(dir.join(format!("{name}.calls")))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn probe(path: &[&Path], dirs: Vec<PathBuf>, timeout: Duration) -> Probe {
    Probe {
        path_var: Some(std::env::join_paths(path).unwrap()),
        pathext: Some(".COM;.EXE;.BAT;.CMD".into()),
        dirs,
        timeout,
    }
}

/// The same file; Windows names may differ in case (`PATHEXT` is upper case).
fn assert_same(found: &str, path: &Path) {
    let fold = |text: &str| {
        if cfg!(windows) {
            text.to_lowercase()
        } else {
            text.to_string()
        }
    };
    assert_eq!(fold(found), fold(&path.to_string_lossy()));
}

fn by<'a>(found: &'a [Found], name: &str) -> &'a Found {
    found
        .iter()
        .find(|f| f.name == name)
        .unwrap_or_else(|| panic!("{name} not in {found:#?}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn every_kind_of_tool_is_reported_as_it_is() {
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("bin");
    let other = root.path().join("other");
    let claude = install(&bin, "claude", "ok 2.1.0 (Claude Code)");
    let codex = install(&other, "codex-own", "ok codex-cli 0.9.1");
    // On PATH too, but the owner's program wins.
    install(&bin, "codex", "fail");
    install(&bin, "broke", "fail");
    install(&bin, "slow", "hang");
    install(&bin, "mine", "quiet");
    let wanted = Wanted {
        paths: BTreeMap::from([("codex".into(), codex.to_string_lossy().into_owned())]),
        custom: vec![
            CustomTool {
                name: "broke".into(),
                test_command: "broke --version".into(),
            },
            CustomTool {
                name: "slow".into(),
                test_command: "slow --version".into(),
            },
            CustomTool {
                name: "mine".into(),
                test_command: r#"mine --check "two words""#.into(),
            },
            CustomTool {
                name: "absent".into(),
                test_command: "absent --version".into(),
            },
        ],
    };
    let began = Instant::now();
    let found = tools::detect(&probe(&[&bin], Vec::new(), Duration::from_secs(1)), &wanted).await;
    // The checks run side by side: the slow one does not hold up the rest,
    // and it is given up after its time limit.
    assert!(
        began.elapsed() < Duration::from_secs(8),
        "{:?}",
        began.elapsed()
    );
    let names: Vec<&str> = found.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(
        names,
        ["absent", "broke", "claude", "codex", "git", "mine", "slow"]
    );

    let c = by(&found, "claude");
    assert_eq!(c.status, Status::Ok);
    assert_eq!(c.version, "2.1.0 (Claude Code)");
    assert_same(&c.path, &claude);

    let x = by(&found, "codex");
    assert_eq!(
        (x.status, x.version.as_str()),
        (Status::Ok, "codex-cli 0.9.1")
    );
    assert_same(&x.path, &codex);

    // Nothing on PATH by that name: missing, with no path.
    for name in ["git", "absent"] {
        let m = by(&found, name);
        assert_eq!(m.status, Status::Missing, "{name}");
        assert_eq!((m.version.as_str(), m.path.as_str()), ("", ""));
    }

    let b = by(&found, "broke");
    assert_eq!(b.status, Status::Broken);
    assert_eq!(b.problem.as_deref(), Some("the check exited with code 3"));
    assert!(!b.path.is_empty());

    let s = by(&found, "slow");
    assert_eq!(s.status, Status::Broken);
    assert_eq!(s.problem.as_deref(), Some("no answer within 1 seconds"));

    // A check that prints nothing but exits 0 works; it has no version.
    let q = by(&found, "mine");
    assert_eq!((q.status, q.version.as_str()), (Status::Ok, ""));

    // Each program was started once, with its check and nothing else; the
    // codex on PATH was never started because the owner named another.
    assert_eq!(calls(&bin, "claude"), ["--version"]);
    assert_eq!(calls(&other, "codex-own"), ["--version"]);
    assert!(calls(&bin, "codex").is_empty());
    assert_eq!(calls(&bin, "broke"), ["--version"]);
    assert_eq!(calls(&bin, "slow"), ["--version"]);
    assert_eq!(calls(&bin, "mine"), ["--check two words"]);

    // The check that ran over was killed with its time limit, not left running.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(!bin.join("slow.alive").exists());

    // The report never claims a sign-in.
    let report = tools::report(&found);
    assert!(
        report
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["signed_in"] == "unknown")
    );
}

/// A fake home with the usual install folders, the sign-in files Claude and
/// Codex keep, and the environment that points at them.
struct Home {
    _root: tempfile::TempDir,
    vars: Vec<(&'static str, OsString)>,
    sign_ins: Vec<PathBuf>,
    npm: PathBuf,
    program: PathBuf,
}

fn home() -> Home {
    let root = tempfile::tempdir().unwrap();
    let r = root.path().to_path_buf();
    let (vars, profile, npm, program) = if cfg!(windows) {
        let vars = vec![
            ("APPDATA", r.join("roaming").into_os_string()),
            ("USERPROFILE", r.join("me").into_os_string()),
            ("LOCALAPPDATA", r.join("local").into_os_string()),
        ];
        (
            vars,
            r.join("me"),
            r.join("roaming").join("npm"),
            r.join("local").join("Programs").join("Codex").join("bin"),
        )
    } else {
        let vars = vec![("HOME", r.join("me").into_os_string())];
        (
            vars,
            r.join("me"),
            r.join("me").join(".npm-global").join("bin"),
            r.join("me").join(".local").join("bin"),
        )
    };
    let sign_ins = vec![
        profile.join(".claude").join(".credentials.json"),
        profile.join(".claude.json"),
        profile.join(".codex").join("auth.json"),
    ];
    for file in &sign_ins {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "secret").unwrap();
    }
    Home {
        _root: root,
        vars,
        sign_ins,
        npm,
        program,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tools_in_the_install_folders_are_found_and_sign_in_files_are_left_alone() {
    let home = home();
    let claude = install(&home.npm, "claude", "ok 2.1.0 (Claude Code)");
    let codex = install(&home.program, "codex", "ok codex-cli 0.9.1");
    let vars = home.vars.clone();
    let dirs = aurora_worker::platform::install_dirs(&move |name| {
        vars.iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.clone())
    });
    let empty = tempfile::tempdir().unwrap();
    let probe = probe(&[empty.path()], dirs, Duration::from_secs(10));
    let modified: Vec<_> = home
        .sign_ins
        .iter()
        .map(|f| std::fs::metadata(f).unwrap().modified().unwrap())
        .collect();
    let found = held_shut(&home.sign_ins, tools::detect(&probe, &Wanted::default())).await;

    assert_eq!(by(&found, "claude").status, Status::Ok);
    assert_same(&by(&found, "claude").path, &claude);
    assert_eq!(by(&found, "codex").status, Status::Ok);
    assert_same(&by(&found, "codex").path, &codex);
    assert_eq!(by(&found, "git").status, Status::Missing);
    // Only the version checks were started: no agent, no sign-in or status
    // command.
    assert_eq!(calls(&home.npm, "claude"), ["--version"]);
    assert_eq!(calls(&home.program, "codex"), ["--version"]);
    // The sign-in files are as they were.
    for (file, before) in home.sign_ins.iter().zip(modified) {
        assert_eq!(std::fs::read_to_string(file).unwrap(), "secret");
        assert_eq!(std::fs::metadata(file).unwrap().modified().unwrap(), before);
    }
}

/// Runs `work` while the sign-in files are open with no sharing (Windows),
/// so no read of them could succeed meanwhile.
async fn held_shut<T>(files: &[PathBuf], work: impl std::future::Future<Output = T>) -> T {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let held: Vec<std::fs::File> = files
            .iter()
            .map(|f| {
                std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(f)
                    .unwrap()
            })
            .collect();
        // While held, no one else can open them.
        assert!(std::fs::read(&files[0]).is_err());
        let out = work.await;
        drop(held);
        out
    }
    #[cfg(not(windows))]
    {
        let _ = files;
        work.await
    }
}
