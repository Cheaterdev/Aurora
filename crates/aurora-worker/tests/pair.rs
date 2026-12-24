//! `aurora-worker pair` against a real server in this process: the file it
//! writes, who may read it, and what the server refuses.

use std::path::Path;

use aurora_store::Store;
use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::workers;
use aurora_worker::config::{self, Overrides};
use aurora_worker::pair::{self, PairOptions};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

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
    let owner = Principal {
        user_id: 1,
        role: Role::Owner,
        scope: Scope::Write,
    };
    store
        .write(move |tx| {
            Ok(workers::create_pairing_code(tx, aurora_store::now_millis(), &owner)?.code)
        })
        .await
        .unwrap()
}

fn options(name: &str) -> PairOptions {
    PairOptions {
        allow_http: false,
        name: Some(name.into()),
    }
}

#[tokio::test]
async fn pairing_saves_the_address_and_key_for_this_user_only() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path()).await;
    let file = dir.path().join("worker").join(config::FILE_NAME);
    let code = code(&server.store).await;

    let paired = pair::pair(&server.address, &code, &options("BUILD-PC"), &file)
        .await
        .unwrap();
    assert_eq!(paired.worker_name, "BUILD-PC");
    assert_eq!(paired.server, server.address);

    let saved = config::load_file(&file).unwrap().expect("the file");
    assert!(saved.key.starts_with("aur_"));
    assert!(!saved.allow_http, "loopback needs no permission");
    let names: Vec<_> = std::fs::read_dir(file.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 1, "no temporary file is left: {names:?}");

    // The later commands find both in the file.
    let resolved = config::resolve(&Overrides::default(), &|_| None, &file).unwrap();
    assert_eq!(resolved.key, saved.key);
    assert_eq!(resolved.server.to_string(), server.address);

    // The key works only on the worker routes.
    let workers = server.store.read(workers::list_workers).await.unwrap();
    assert_eq!(workers.len(), 1);
    assert_eq!(workers[0].name, "BUILD-PC");
    let found = server
        .store
        .read({
            let key = saved.key.clone();
            move |c| aurora_store::auth::authenticate_key(c, aurora_store::now_millis(), &key)
        })
        .await
        .unwrap()
        .expect("the key is known");
    assert_eq!(found.worker, Some(workers[0].id));

    #[cfg(windows)]
    {
        use aurora_worker::platform::{SYSTEM_SID, current_user, read_access};
        let access = read_access(&file).unwrap();
        assert!(access.protected, "nothing is inherited from the folder");
        let mut sids: Vec<String> = access.entries.iter().map(|e| e.sid.clone()).collect();
        sids.sort();
        let mut expected = vec![current_user().unwrap(), SYSTEM_SID.to_string()];
        expected.sort();
        assert_eq!(sids, expected, "{access:?}");
        assert!(access.entries.iter().all(|e| e.allowed), "{access:?}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // A used code is refused, and the file is left as it was.
    let err = pair::pair(&server.address, &code, &options("OTHER-PC"), &file)
        .await
        .unwrap_err();
    assert!(
        err.contains("401") && err.contains("unknown, used or expired"),
        "{err}"
    );
    assert_eq!(config::load_file(&file).unwrap().unwrap().key, saved.key);
}

#[tokio::test]
async fn a_wrong_code_writes_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path()).await;
    let file = dir.path().join(config::FILE_NAME);
    let err = pair::pair(&server.address, "ABCD-EFGH", &options("PC"), &file)
        .await
        .unwrap_err();
    assert!(err.contains("401"), "{err}");
    assert!(!file.exists());
}

#[tokio::test]
async fn plain_http_to_another_machine_is_refused_before_anything_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(config::FILE_NAME);
    // Nothing listens there; the refusal must come first, not a connect error.
    let err = pair::pair("http://192.0.2.1:8787", "ABCD-EFGH", &options("PC"), &file)
        .await
        .unwrap_err();
    assert!(err.contains("--allow-http"), "{err}");
    assert!(!file.exists());
}
