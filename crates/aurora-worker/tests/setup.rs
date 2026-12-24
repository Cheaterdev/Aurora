//! `aurora-worker setup` against a real server in this process and a Task
//! Scheduler in memory: what it copies, when it pairs and when it restarts.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::time::Duration;

use aurora_store::Store;
use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::workers;
use aurora_worker::config;
use aurora_worker::pair::{PairArgs, PairOptions};
use aurora_worker::service::setup::{self, Machine, Outcome};
use aurora_worker::service::{STOP_FILE, Scheduler, TaskState, Wait};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const OWNER: Principal = Principal {
    user_id: 1,
    role: Role::Owner,
    scope: Scope::Write,
};

/// A running task ends by itself once the stop file is in `folder`.
struct Fake {
    folder: PathBuf,
    running: Cell<bool>,
    installed: Cell<bool>,
    calls: RefCell<Vec<&'static str>>,
}

impl Scheduler for Fake {
    fn create(&self, _: &str, _: &str) -> Result<(), String> {
        self.installed.set(true);
        self.calls.borrow_mut().push("create");
        Ok(())
    }
    fn start(&self, _: &str) -> Result<(), String> {
        self.running.set(true);
        self.calls.borrow_mut().push("start");
        Ok(())
    }
    fn state(&self, _: &str) -> Result<TaskState, String> {
        if self.folder.join(STOP_FILE).exists() {
            self.running.set(false);
            self.calls.borrow_mut().push("stopped");
        }
        Ok(match (self.installed.get(), self.running.get()) {
            (_, true) => TaskState::Running,
            (true, false) => TaskState::Ready,
            (false, false) => TaskState::Missing,
        })
    }
    fn end(&self, _: &str) -> Result<(), String> {
        Err("the worker stops by itself".into())
    }
    fn delete(&self, _: &str) -> Result<(), String> {
        Err("setup removes no task".into())
    }
}

struct Server {
    address: String,
    store: Store,
    _stop: oneshot::Sender<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.store.close_blocking();
    }
}

async fn start(dir: &Path) -> Server {
    let store = Store::open(dir.join("test.db")).unwrap();
    store
        .write(|tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (1, 'owner', 'human', 'owner')",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let (stop, stopped) = oneshot::channel::<()>();
    tokio::spawn(aurora::serve_with(
        listener,
        store.clone(),
        async {
            let _ = stopped.await;
        },
        aurora::ShutdownHooks::new(),
        None,
    ));
    Server {
        address,
        store,
        _stop: stop,
    }
}

async fn code(store: &Store) -> String {
    store
        .write(|tx| Ok(workers::create_pairing_code(tx, aurora_store::now_millis(), &OWNER)?.code))
        .await
        .unwrap()
}

struct Pc {
    file: PathBuf,
    download: PathBuf,
    scheduler: Fake,
}

impl Pc {
    fn new(dir: &Path) -> Pc {
        let folder = dir.join("worker");
        let download = dir.join("download.exe");
        std::fs::write(&download, b"version one").unwrap();
        Pc {
            file: folder.join(config::FILE_NAME),
            download,
            scheduler: Fake {
                folder,
                running: Cell::new(false),
                installed: Cell::new(false),
                calls: RefCell::default(),
            },
        }
    }

    fn kept(&self) -> PathBuf {
        self.file.with_file_name(setup::program_name())
    }

    async fn setup(&self, address: &str, code: &str) -> Result<Outcome, String> {
        self.scheduler.calls.borrow_mut().clear();
        let args = PairArgs {
            address: address.into(),
            code: code.into(),
            options: PairOptions {
                allow_http: false,
                name: Some("BUILD-PC".into()),
            },
            config: None,
        };
        let machine = Machine {
            file: &self.file,
            config: None,
            program: &self.download,
            user: "PC\\ann",
            conhost: Path::new("conhost.exe"),
        };
        let wait = Wait {
            limit: Duration::from_secs(5),
            every: Duration::from_millis(1),
        };
        setup::setup(&self.scheduler, &args, &machine, wait).await
    }

    fn calls(&self) -> Vec<&'static str> {
        self.scheduler.calls.borrow().clone()
    }
}

async fn paired(store: &Store) -> Vec<workers::Worker> {
    store.read(workers::list_workers).await.unwrap()
}

#[tokio::test]
async fn setup_pairs_once_updates_the_program_and_repeats_safely() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path()).await;
    let pc = Pc::new(dir.path());
    let first_code = code(&server.store).await;

    let done = pc.setup(&server.address, &first_code).await.unwrap();
    assert!(done.started);
    assert_eq!(done.program, pc.kept());
    assert_eq!(std::fs::read(pc.kept()).unwrap(), b"version one");
    assert_eq!(pc.calls(), ["create", "start"]);
    let key = config::load_file(&pc.file).unwrap().unwrap().key;

    // The same command again: the used code does not matter, nothing restarts.
    let again = pc.setup(&server.address, &first_code).await.unwrap();
    assert!(!again.started);
    assert!(again.said[0].contains("Already paired"), "{:?}", again.said);
    assert_eq!(pc.calls(), ["create"]);
    assert_eq!(paired(&server.store).await.len(), 1);

    // A newer program replaces the kept one and the worker restarts.
    std::fs::write(&pc.download, b"version two").unwrap();
    let updated = pc.setup(&server.address, "USED-CODE").await.unwrap();
    assert!(updated.started);
    assert_eq!(std::fs::read(pc.kept()).unwrap(), b"version two");
    assert_eq!(pc.calls(), ["stopped", "create", "start"]);
    assert!(!pc.scheduler.folder.join(STOP_FILE).exists());
    assert_eq!(config::load_file(&pc.file).unwrap().unwrap().key, key);
    assert_eq!(paired(&server.store).await.len(), 1);

    // Run from the kept program itself, nothing is copied.
    let kept = Pc {
        download: pc.kept(),
        ..pc
    };
    let done = kept.setup(&server.address, "USED-CODE").await.unwrap();
    assert!(
        !done.said.iter().any(|line| line.starts_with("Copied")),
        "{:?}",
        done.said
    );

    // A revoked worker pairs again with a new code.
    let id = paired(&server.store).await[0].id;
    server
        .store
        .write(move |tx| {
            workers::revoke(tx, aurora_store::now_millis(), &OWNER, id)?;
            Ok(())
        })
        .await
        .unwrap();
    let new_code = code(&server.store).await;
    kept.setup(&server.address, &new_code).await.unwrap();
    assert_eq!(paired(&server.store).await.len(), 2);
    assert_ne!(config::load_file(&kept.file).unwrap().unwrap().key, key);
    assert_eq!(kept.calls(), ["stopped", "create", "start"]);
}

#[tokio::test]
async fn a_refused_code_leaves_the_machine_alone() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path()).await;
    let pc = Pc::new(dir.path());
    let err = pc.setup(&server.address, "ABCD-EFGH").await.unwrap_err();
    assert!(err.contains("401"), "{err}");
    assert!(!pc.file.exists() && !pc.kept().exists());
    assert!(pc.calls().is_empty());
}
