//! SQLite storage for Aurora: connection setup, forward-only migrations and a
//! single writer task. Every write goes through [`Store::write`]; reads use
//! their own read-only connections via [`Store::read`].

/// SQL condition on a blocker issue `b` joined to its column `bc`; a macro so
/// it can be part of `concat!` in constants. Defined before the modules that use it.
macro_rules! open_blocker {
    () => {
        "b.archived = 0 AND bc.state_type NOT IN ('completed', 'canceled')"
    };
}

pub mod agents;
pub mod area_versions;
pub mod areas;
pub mod artifact_retention;
pub mod artifact_review;
pub mod artifacts;
pub mod asked;
pub mod auth;
pub mod automations;
mod backup;
pub mod blocker_hold;
pub mod card_chats;
pub mod card_review;
pub mod changes;
pub mod comments;
pub mod completion;
pub mod confirmation;
pub mod contexts;
pub mod coordinator;
pub mod coordinator_model;
mod coordinator_watch;
pub mod copies;
pub mod cycle_check;
mod cycle_tree;
pub mod cycles;
pub mod dashboard;
pub mod dashboards;
pub mod documents;
pub mod events;
pub mod extensions;
pub mod failpoints;
mod flushing;
pub mod follow_up;
pub mod fsio;
pub mod gate_recheck;
pub mod gates;
pub mod graph;
mod idea_conversion;
pub mod idea_delivery;
pub mod idea_discovery;
pub mod idea_evaluation;
pub mod idea_planner;
pub mod idea_planning;
pub mod idea_replanning;
mod idea_state;
pub mod idea_tracing;
pub mod ideas;
pub mod import;
pub mod inbox;
pub mod inbox_triage;
pub mod initiative_cards;
pub mod initiative_content;
pub mod initiatives;
pub mod intake;
pub mod integration;
mod integrity;
pub mod invariants;
pub mod issues;
pub mod links;
mod location;
pub mod marks;
mod migrations;
pub mod move_rules;
pub mod notes;
pub mod notifications;
pub mod outcome;
pub mod parents;
pub mod plan_approval;
pub mod plans;
#[cfg_attr(windows, path = "platform/windows.rs")]
#[cfg_attr(not(windows), path = "platform/other.rs")]
mod platform;
pub mod preferences;
pub mod project_contexts;
pub mod projects;
pub mod prompt;
pub mod questions;
pub mod remote_base_builds;
pub mod remote_runs;
pub mod removal;
pub mod replay;
pub mod request_log;
pub mod retention;
pub mod review_comments;
pub mod review_gate;
pub mod review_notes;
pub mod reviews;
pub mod run_continue;
pub mod run_list;
pub mod run_restart;
pub mod runs;
pub mod search;
pub mod settings;
pub mod snapshot;
pub mod start_blockers;
pub mod team_areas;
pub mod team_base;
pub mod team_base_build;
mod team_upgrade;
pub mod teams;
pub mod test_definitions;
pub mod thread_retention;
pub mod threads;
pub mod validation_gate;
pub mod validation_policy;
pub mod validation_runs;
pub mod validation_triggers;
pub mod webhooks;
pub mod why_blocked;
pub mod worker_folders;
pub mod workers;
pub mod workflow_auto_pause;
pub(crate) mod workflow_check;
pub mod workflow_checks;
pub mod workflow_engine;
pub mod workflow_layout;
pub mod workflow_limits;
pub mod workflow_marks;
pub mod workflow_plan;
pub mod workflow_templates;
pub mod workflows;
pub mod write_limit;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use migrations::Migration;
use rusqlite::{Connection, OpenFlags, Transaction};
use tokio::sync::{mpsc, oneshot};

pub use flushing::keep_flushing;
pub use integrity::IntegrityCheck;
pub use location::{synced_folder_reason, unsafe_reason};
pub use migrations::latest_version;
pub use projects::Rejection;
pub use rusqlite;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_QUEUE_DEPTH: usize = 256;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error(
        "database schema version {found} is newer than this binary supports ({supported}); \
         refusing to start, use a newer build"
    )]
    DatabaseTooNew { found: i64, supported: i64 },
    #[error("journal mode is {0:?}, WAL could not be enabled")]
    WalUnavailable(String),
    #[error("could not start the writer thread: {0}")]
    WriterSpawn(#[source] std::io::Error),
    #[error("a store operation panicked")]
    Panicked,
    #[error("the store is closed")]
    Closed,
    #[error("the operating system could not provide random bytes")]
    Random,
    #[error("could not encode a response: {0}")]
    Encoding(#[from] serde_json::Error),
    #[error("password hashing failed: {0}")]
    Hashing(String),
    /// The request was understood and refused; nothing was changed.
    #[error(transparent)]
    Rejected(#[from] Rejection),
    #[error(
        "the database {path} failed the {check} integrity check; refusing to start.\n{details}\n{hint}"
    )]
    IntegrityCheckFailed {
        path: PathBuf,
        check: &'static str,
        details: String,
        hint: String,
    },
    #[error(
        "refusing to use the database {path}: {reason}. SQLite needs local-disk locking and \
         flushing to be safe; move the database to a local, unsynced folder \
         (or pass --allow-unsafe-location for development only)"
    )]
    UnsafeLocation { path: PathBuf, reason: String },
    #[error(
        "could not back up the database before migrating ({path}): {reason}; \
         refusing to start, nothing was migrated"
    )]
    BackupFailed { path: PathBuf, reason: String },
    #[error("{0}")]
    Snapshot(String),
    #[error("cannot write the run marker {path}: {source}")]
    Marker {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl StoreError {
    /// Whether the operation failed because the disk is full. Nothing was
    /// changed; the same call works again once space returns.
    pub fn is_disk_full(&self) -> bool {
        match self {
            StoreError::Sqlite(rusqlite::Error::SqliteFailure(failure, _)) => {
                failure.code == rusqlite::ErrorCode::DiskFull
            }
            StoreError::Marker { source, .. } => fsio::is_disk_full(source),
            _ => false,
        }
    }
}

/// Settings for [`Store::open_with`].
#[derive(Debug, Clone, Default)]
pub struct OpenOptions {
    /// Where backups are expected; `None` means [`default_backup_dir`].
    pub backup_dir: Option<PathBuf>,
    /// Skip the network / synced-folder refusal (development and tests).
    pub allow_unsafe_location: bool,
    /// How long request ids are remembered; `None` means
    /// [`request_log::DEFAULT_RETENTION`].
    pub request_retention: Option<Duration>,
    /// The server's public base URL from the start flag (`http://host:port`,
    /// no trailing slash); it wins over the stored setting. Validate with
    /// [`normalize_public_url`] first; `None` means the stored setting, if
    /// any, is used (see [`settings`]).
    pub public_url: Option<String>,
    /// The caller has just created the `.running` marker itself (an offline
    /// command that claims the data file first), so a marker on disk is not a
    /// sign of a crash and the quick check is enough.
    pub marker_claimed: bool,
}

/// Checks a public base URL and returns it without trailing slashes: an
/// `http` or `https` URL with a host, no user info, query or fragment, no
/// whitespace or control characters, at most 200 characters.
pub fn normalize_public_url(text: &str) -> Result<String, String> {
    let url = text.trim().trim_end_matches('/');
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or("must start with http:// or https://")?;
    let authority = rest.split('/').next().unwrap_or("");
    if url.chars().count() > 200 {
        return Err("must be at most 200 characters".into());
    }
    if authority.is_empty() || authority.starts_with(':') || authority.contains('@') {
        return Err("needs a host and must not contain user info".into());
    }
    if url.contains(['?', '#']) {
        return Err("must not contain a query or a fragment".into());
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("must not contain spaces or control characters".into());
    }
    Ok(url.to_string())
}

/// What [`Store::open_with`] did, for logging and for later start-up steps.
#[derive(Debug, Clone)]
pub struct OpenReport {
    pub integrity_check: IntegrityCheck,
    /// The `.running` marker was left over from a run that did not close the store.
    pub unclean_shutdown: bool,
    /// The location refusal was skipped although the location looked unsafe.
    pub unsafe_location_overridden: Option<String>,
    pub backup_dir: PathBuf,
    /// The backup taken before pending migrations, if there were any to apply
    /// to an existing database.
    pub backup: Option<PathBuf>,
}

/// `<db file name>.backups` next to the database file.
pub fn default_backup_dir(db_path: &Path) -> PathBuf {
    sibling(db_path, ".backups")
}

/// The marker file that exists while a store is open: `<db file name>.running`.
pub fn marker_path(db_path: &Path) -> PathBuf {
    sibling(db_path, ".running")
}

fn sibling(db_path: &Path, suffix: &str) -> PathBuf {
    let mut name = db_path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    db_path.with_file_name(name)
}

/// Unix milliseconds, the unit of every stored time.
pub fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn write_marker(path: &Path) -> std::io::Result<()> {
    fsio::write_atomic(path, format!("pid {}\n", std::process::id()).as_bytes())
}

type WriteJob = Box<dyn FnOnce(&mut Connection) + Send>;

struct Inner {
    path: PathBuf,
    schema_version: i64,
    report: OpenReport,
    marker: PathBuf,
    request_retention: Duration,
    public_url: settings::LiveUrl,
    sender: Mutex<Option<mpsc::Sender<WriteJob>>>,
    /// The writer returns whether its final checkpoint succeeded.
    writer: Mutex<Option<JoinHandle<bool>>>,
    reads: Arc<Reads>,
}

/// Counts the reads that are queued or running, so closing can wait for them.
#[derive(Default)]
struct Reads {
    open: Mutex<usize>,
    done: Condvar,
}

impl Reads {
    fn wait(&self) {
        let open = lock(&self.open);
        drop(self.done.wait_while(open, |open| *open > 0));
    }
}

struct Reading(Arc<Reads>);

impl Reading {
    fn start(reads: &Arc<Reads>) -> Reading {
        *lock(&reads.open) += 1;
        Reading(reads.clone())
    }
}

impl Drop for Reading {
    fn drop(&mut self) {
        *lock(&self.0.open) -= 1;
        self.0.done.notify_all();
    }
}

impl Drop for Inner {
    /// Waits for the writer, so the database files are closed once the last
    /// handle is gone; Windows cannot remove their folder before that. The run
    /// marker stays: only [`Store::close`] declares a clean stop.
    fn drop(&mut self) {
        drop(lock(&self.sender).take());
        if let Some(writer) = lock(&self.writer).take()
            // A queued job may own the last handle, and a thread cannot join itself.
            && writer.thread().id() != std::thread::current().id()
        {
            let _ = writer.join();
        }
    }
}

/// Cheap to clone; all clones share one writer.
#[derive(Clone)]
pub struct Store {
    inner: Arc<Inner>,
}

impl Store {
    /// [`Store::open_with`] with default options.
    pub fn open(path: impl AsRef<Path>) -> Result<Store, StoreError> {
        Store::open_with(path, &OpenOptions::default())
    }

    /// Checks the location, checks integrity, applies pending migrations and
    /// starts the writer thread, in that order. Blocks briefly; call before
    /// serving requests. Nothing is migrated or written to a database that
    /// fails its integrity check.
    pub fn open_with(path: impl AsRef<Path>, options: &OpenOptions) -> Result<Store, StoreError> {
        Store::open_inner(path.as_ref(), options, migrations::MIGRATIONS)
    }

    /// Opens `path` applying only the first `version` migrations, which builds
    /// a database as an older release left it. For crash tests of the
    /// migration path; not part of the product.
    #[cfg(any(test, feature = "failpoints"))]
    pub fn open_at_version(path: impl AsRef<Path>, version: usize) -> Result<Store, StoreError> {
        let list = migrations::MIGRATIONS
            .get(..version)
            .unwrap_or(migrations::MIGRATIONS);
        Store::open_inner(path.as_ref(), &OpenOptions::default(), list)
    }

    #[cfg(test)]
    fn open_with_migrations(
        path: impl AsRef<Path>,
        options: &OpenOptions,
        migration_list: &[Migration],
    ) -> Result<Store, StoreError> {
        Store::open_inner(path.as_ref(), options, migration_list)
    }

    fn open_inner(
        path: &Path,
        options: &OpenOptions,
        migration_list: &[Migration],
    ) -> Result<Store, StoreError> {
        let path = path.to_path_buf();
        let backup_dir = options
            .backup_dir
            .clone()
            .unwrap_or_else(|| default_backup_dir(&path));

        let mut unsafe_location_overridden = None;
        if let Some(reason) = location::unsafe_reason(&path) {
            if !options.allow_unsafe_location {
                return Err(StoreError::UnsafeLocation { path, reason });
            }
            tracing::warn!(
                path = %path.display(), %reason,
                "UNSAFE DATABASE LOCATION ALLOWED by override; committed data may be lost or corrupted"
            );
            unsafe_location_overridden = Some(reason);
        }

        let marker = marker_path(&path);
        let unclean_shutdown = marker.exists() && !options.marker_claimed;
        let integrity_check = if unclean_shutdown {
            tracing::warn!(
                marker = %marker.display(),
                "previous run did not shut down cleanly; running the full integrity check"
            );
            IntegrityCheck::Full
        } else {
            IntegrityCheck::Quick
        };

        let conn = Connection::open(&path)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        if let Err(details) = integrity::run(&conn, integrity_check) {
            return Err(StoreError::IntegrityCheckFailed {
                hint: integrity::recovery_hint(&backup_dir),
                path,
                check: integrity_check.name(),
                details,
            });
        }

        write_marker(&marker).map_err(|source| StoreError::Marker {
            path: marker.clone(),
            source,
        })?;
        // A marker this call created must not outlive a failed open, or the
        // next start would wrongly look like a crash recovery.
        let report = OpenReport {
            integrity_check,
            unclean_shutdown,
            unsafe_location_overridden,
            backup_dir,
            backup: None,
        };
        let retention = options
            .request_retention
            .unwrap_or(request_log::DEFAULT_RETENTION);
        let started = Store::start(
            path,
            conn,
            marker.clone(),
            report,
            retention,
            options.public_url.clone(),
            migration_list,
        );
        if started.is_err() && !unclean_shutdown {
            let _ = std::fs::remove_file(&marker);
        }
        started
    }

    fn start(
        path: PathBuf,
        mut conn: Connection,
        marker: PathBuf,
        mut report: OpenReport,
        request_retention: Duration,
        public_url: Option<String>,
        migration_list: &[Migration],
    ) -> Result<Store, StoreError> {
        apply_pragmas(&conn, true)?;
        let current = migrations::recorded_version(&conn, migration_list)?;
        let latest = migrations::latest_of(migration_list);
        if current >= 1 && latest > current {
            let taken = backup::take(&conn, &path, &report.backup_dir, current)?;
            tracing::info!(
                backup = %taken.display(), from_version = current, to_version = latest,
                "backed up the database before migrating"
            );
            report.backup = Some(taken);
        }
        let schema_version = migrations::migrate(&mut conn, migration_list, current)?;
        let public_url = load_public_url(&conn, public_url)?;

        let (sender, mut receiver) = mpsc::channel::<WriteJob>(WRITE_QUEUE_DEPTH);
        let writer = std::thread::Builder::new()
            .name("aurora-writer".into())
            .spawn(move || {
                while let Some(job) = receiver.blocking_recv() {
                    job(&mut conn);
                }
                let checkpointed = checkpoint_truncate(&conn);
                // Close the connection here so the join below implies it is closed.
                drop(conn);
                checkpointed
            })
            .map_err(StoreError::WriterSpawn)?;

        Ok(Store {
            inner: Arc::new(Inner {
                path,
                schema_version,
                report,
                marker,
                request_retention,
                public_url,
                sender: Mutex::new(Some(sender)),
                writer: Mutex::new(Some(writer)),
                reads: Arc::default(),
            }),
        })
    }

    pub fn schema_version(&self) -> i64 {
        self.inner.schema_version
    }

    pub fn open_report(&self) -> &OpenReport {
        &self.inner.report
    }

    /// Where backups are expected (and where the pre-migration backups are written).
    pub fn backup_dir(&self) -> &Path {
        &self.inner.report.backup_dir
    }

    /// How long request ids are remembered; see [`request_log`].
    pub fn request_retention(&self) -> Duration {
        self.inner.request_retention
    }

    /// The public base URL in effect now, without a trailing slash: the start
    /// flag, else the stored setting. Read it at each use; it can change.
    pub fn public_url(&self) -> Option<String> {
        self.inner.public_url.current()
    }

    /// The public address with where it comes from, for the settings page.
    pub fn public_address(&self) -> settings::PublicAddress {
        self.inner.public_url.address()
    }

    /// A handle that always answers the address in effect, for parts of the
    /// server that do not hold the store.
    pub fn live_public_url(&self) -> settings::LiveUrl {
        self.inner.public_url.clone()
    }

    /// Stores (or with `None` or a blank value clears) the public address, as
    /// [`settings::set`] does, under the request id `request` if one is given:
    /// a repeated id changes nothing and answers [`request_log::Run::Replayed`].
    /// A fresh reply's body is the stored value as JSON (`null` when cleared).
    pub async fn set_public_url(
        &self,
        actor: auth::Principal,
        value: Option<String>,
        request: Option<request_log::RequestKey>,
    ) -> Result<request_log::Run, StoreError> {
        let now = now_millis();
        let retention = self.inner.request_retention;
        let (run, at_event, stored) = self
            .write(move |tx| {
                let run = request_log::run(tx, request.as_ref(), now, retention, || {
                    let stored =
                        settings::set(tx, now, &actor, settings::PUBLIC_URL, value.as_deref())?;
                    Ok(request_log::Reply::new(
                        200,
                        serde_json::to_string(&stored)?,
                    ))
                })?;
                let at_event = events::latest_event_id(tx)?;
                Ok((run, at_event, settings::get(tx, settings::PUBLIC_URL)?))
            })
            .await?;
        self.inner.public_url.observe(at_event, stored);
        Ok(run)
    }

    /// Deletes one batch (at most [`request_log::PURGE_BATCH`]) of expired
    /// request ids as of `now` and returns how many; call again while it
    /// returns a full batch. Each call is its own short write.
    pub async fn purge_request_log(&self, now: i64) -> Result<usize, StoreError> {
        let retention = self.inner.request_retention;
        self.write_with(false, move |tx| {
            request_log::purge_expired(tx, now, retention, request_log::PURGE_BATCH)
        })
        .await
    }

    /// The database file.
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// Like [`Store::write`] for background tasks (the runner): the write does
    /// not count toward the `before_commit` / `after_commit` failpoint hits, so
    /// those keep counting only the writes a client asked for.
    pub async fn write_background<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        self.write_with(false, f).await
    }

    /// Runs `f` in a transaction on the writer thread. The transaction commits
    /// if `f` returns `Ok` and rolls back on `Err` or panic.
    pub async fn write<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        self.write_with(true, f).await
    }

    /// `failpoints` is `false` for maintenance writes, so that a failpoint's
    /// hit count counts only the writes a client asked for.
    async fn write_with<T, F>(&self, failpoints: bool, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        let sender = lock(&self.inner.sender)
            .as_ref()
            .cloned()
            .ok_or(StoreError::Closed)?;
        let (reply, response) = oneshot::channel();
        // Read on the calling task; the job runs on the writer thread.
        let caller = workflow_limits::caller();
        let job: WriteJob = Box::new(move |conn| {
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                let (run, limits) = caller.unzip();
                let _under = projects::UnderLimits::enter(limits);
                let tx = conn.transaction()?;
                let before = match run {
                    Some(_) => events::latest_event_id(&tx)?,
                    None => 0,
                };
                let own = match run {
                    Some(run) => workflow_check::before_run_write(&tx, run)?,
                    None => None,
                };
                let value = f(&tx)?;
                // In the same transaction, before any consumer can see them.
                if let Some(run) = run {
                    workflow_engine::follow_run(&tx, run, before)?;
                }
                if let Some(own) = own {
                    workflow_plan::keep(&tx, &own)?;
                }
                if failpoints {
                    failpoints::hit(failpoints::Point::BeforeCommit);
                }
                tx.commit()?;
                if failpoints {
                    failpoints::hit(failpoints::Point::AfterCommit);
                }
                Ok(value)
            }))
            .unwrap_or(Err(StoreError::Panicked));
            let _ = reply.send(outcome);
        });
        sender.send(job).await.map_err(|_| StoreError::Closed)?;
        // The writer stops once every sender is gone, and `close_blocking` may
        // be waiting for that on the thread that would resume this task.
        drop(sender);
        response.await.map_err(|_| StoreError::Closed)?
    }

    /// Rewrites the database file without its free pages (`VACUUM`) and returns
    /// the file sizes (database plus WAL) before and after. SQLite builds the
    /// new file beside the old one and swaps it inside a transaction, so a crash
    /// leaves the old or the new file, never half. Needs free disk space about
    /// the size of the database, and blocks every other write while it runs:
    /// meant for the offline `aurora compact` command.
    pub async fn compact(&self) -> Result<(u64, u64), StoreError> {
        let sender = lock(&self.inner.sender)
            .as_ref()
            .cloned()
            .ok_or(StoreError::Closed)?;
        let path = self.inner.path.clone();
        let (reply, response) = oneshot::channel();
        let job: WriteJob = Box::new(move |conn| {
            let size = |path: &Path| {
                let mut wal = path.as_os_str().to_owned();
                wal.push("-wal");
                let of = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.len());
                of(path) + of(Path::new(&wal))
            };
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                let before = size(&path);
                conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;")?;
                conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
                Ok((before, size(&path)))
            }))
            .unwrap_or(Err(StoreError::Panicked));
            let _ = reply.send(outcome);
        });
        sender.send(job).await.map_err(|_| StoreError::Closed)?;
        drop(sender);
        response.await.map_err(|_| StoreError::Closed)?
    }

    /// Runs `f` on a fresh read-only connection.
    pub async fn read<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Connection) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        let path = self.inner.path.clone();
        // Counted before the task is queued, or closing could miss it.
        let reading = Reading::start(&self.inner.reads);
        tokio::task::spawn_blocking(move || {
            // Declared before the connection, so released after it closes.
            let _reading = reading;
            let conn = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            apply_pragmas(&conn, false)?;
            f(&conn)
        })
        .await
        .map_err(|_| StoreError::Panicked)?
    }

    /// Stops accepting writes, lets the writer finish what is already queued,
    /// checkpoints and truncates the WAL, closes the write connection and
    /// removes the run marker. The marker stays unless every step succeeded,
    /// so the next start runs the full integrity check.
    pub async fn close(&self) {
        let store = self.clone();
        if tokio::task::spawn_blocking(move || store.close_blocking())
            .await
            .is_err()
        {
            tracing::error!("closing the store failed; leaving the run marker in place");
        }
    }

    /// [`Store::close`] on the calling thread, for code that cannot await,
    /// such as a `Drop`. Closes the store for every clone, and returns once
    /// reads already running have closed their connections.
    pub fn close_blocking(&self) {
        drop(lock(&self.inner.sender).take());
        let writer = lock(&self.inner.writer).take();
        if let Some(writer) = writer {
            let clean = match writer.join() {
                Ok(checkpointed) => checkpointed,
                Err(_) => {
                    tracing::error!("the writer thread died; leaving the run marker in place");
                    false
                }
            };
            if !clean {
                tracing::warn!(
                    marker = %self.inner.marker.display(),
                    "store did not close cleanly; leaving the run marker so the next start runs the full check"
                );
            } else if let Err(err) = std::fs::remove_file(&self.inner.marker) {
                tracing::warn!(%err, "could not remove the run marker; next start will run the full check");
            }
        }
        self.inner.reads.wait();
    }
}

/// The live public address: the start flag and the stored value. A database
/// opened at an older version (crash tests) has no settings table yet.
fn load_public_url(
    conn: &Connection,
    flag: Option<String>,
) -> Result<settings::LiveUrl, StoreError> {
    let has_table: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'setting')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(settings::LiveUrl::new(flag, 0, None));
    }
    Ok(settings::LiveUrl::new(
        flag,
        events::latest_event_id(conn)?,
        settings::get(conn, settings::PUBLIC_URL)?,
    ))
}

/// `true` when the WAL was fully checkpointed and truncated.
fn checkpoint_truncate(conn: &Connection) -> bool {
    // Row is (busy, wal pages, pages checkpointed); busy = 1 means it could not complete.
    let result = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
        r.get::<_, i64>(0)
    });
    match result {
        Ok(0) => true,
        Ok(_) => {
            tracing::warn!("WAL checkpoint was blocked by another connection");
            false
        }
        Err(err) => {
            tracing::warn!(%err, "WAL checkpoint failed");
            false
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn apply_pragmas(conn: &Connection, writable: bool) -> Result<(), StoreError> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    // Read-only connections cannot switch the mode; the writer already did.
    if writable {
        let mode: String =
            conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(StoreError::WalUnavailable(mode));
        }
    }
    conn.pragma_update(None, "synchronous", flushing::synchronous())?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(())
}

#[cfg(test)]
mod tests_support {
    use rusqlite::Transaction;

    use crate::auth::{Principal, Role, Scope};

    /// The user the plain `projects` and `issues` wrappers below act as. Tests
    /// that care who acted call the real functions with their own principal.
    pub(crate) const TEST_USER_ID: i64 = 4242;

    /// The wrappers' principal; the user row is created on first use because
    /// `event.actor_id` is a foreign key.
    pub(crate) fn test_actor(tx: &Transaction<'_>) -> Principal {
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO user (id, name, kind) VALUES (?1, 'test actor', 'human')",
            [TEST_USER_ID],
        );
        assert!(inserted.is_ok(), "the test actor must be insertable");
        Principal {
            user_id: TEST_USER_ID,
            role: Role::Owner,
            scope: Scope::Write,
        }
    }

    /// The store's write functions, minus the acting user: for tests that do
    /// not look at it. Items defined here shadow the re-exported originals.
    pub(crate) mod projects {
        pub(crate) use crate::projects::*;

        use rusqlite::Transaction;

        use super::test_actor;
        use crate::StoreError;

        pub(crate) fn create_project(
            tx: &Transaction<'_>,
            now: i64,
            key: &str,
            name: &str,
            columns: Option<&[NewColumn]>,
        ) -> Result<ProjectDetail, StoreError> {
            crate::projects::create_project(tx, now, &test_actor(tx), key, name, columns)
        }

        pub(crate) fn rename_project(
            tx: &Transaction<'_>,
            now: i64,
            key: &str,
            name: &str,
        ) -> Result<Project, StoreError> {
            crate::projects::rename_project(tx, now, &test_actor(tx), key, name)
        }

        pub(crate) fn create_column(
            tx: &Transaction<'_>,
            now: i64,
            project: &str,
            name: &str,
            state_type: StateType,
        ) -> Result<Column, StoreError> {
            crate::projects::create_column(tx, now, &test_actor(tx), project, name, state_type)
        }

        pub(crate) fn rename_column(
            tx: &Transaction<'_>,
            now: i64,
            project: &str,
            id: i64,
            name: &str,
        ) -> Result<Column, StoreError> {
            crate::projects::rename_column(tx, now, &test_actor(tx), project, id, name)
        }

        pub(crate) fn reorder_columns(
            tx: &Transaction<'_>,
            now: i64,
            project: &str,
            ids: &[i64],
        ) -> Result<Vec<Column>, StoreError> {
            crate::projects::reorder_columns(tx, now, &test_actor(tx), project, ids)
        }

        pub(crate) fn delete_column(
            tx: &Transaction<'_>,
            now: i64,
            project: &str,
            id: i64,
        ) -> Result<(), StoreError> {
            crate::projects::delete_column(tx, now, &test_actor(tx), project, id)
        }

        pub(crate) fn create_issue_type(
            tx: &Transaction<'_>,
            now: i64,
            project: &str,
            name: &str,
        ) -> Result<IssueType, StoreError> {
            crate::projects::create_issue_type(tx, now, &test_actor(tx), project, name)
        }

        pub(crate) fn rename_issue_type(
            tx: &Transaction<'_>,
            now: i64,
            project: &str,
            id: i64,
            name: &str,
        ) -> Result<IssueType, StoreError> {
            crate::projects::rename_issue_type(tx, now, &test_actor(tx), project, id, name)
        }

        pub(crate) fn delete_issue_type(
            tx: &Transaction<'_>,
            now: i64,
            project: &str,
            id: i64,
        ) -> Result<(), StoreError> {
            crate::projects::delete_issue_type(tx, now, &test_actor(tx), project, id)
        }

        pub(crate) fn create_label(
            tx: &Transaction<'_>,
            now: i64,
            project: &str,
            name: &str,
            color: &str,
        ) -> Result<Label, StoreError> {
            crate::projects::create_label(tx, now, &test_actor(tx), project, name, color)
        }

        pub(crate) fn rename_label(
            tx: &Transaction<'_>,
            now: i64,
            project: &str,
            id: i64,
            name: &str,
        ) -> Result<Label, StoreError> {
            crate::projects::rename_label(tx, now, &test_actor(tx), project, id, name)
        }

        pub(crate) fn recolor_label(
            tx: &Transaction<'_>,
            now: i64,
            project: &str,
            id: i64,
            color: &str,
        ) -> Result<Label, StoreError> {
            crate::projects::recolor_label(tx, now, &test_actor(tx), project, id, color)
        }

        pub(crate) fn delete_label(
            tx: &Transaction<'_>,
            now: i64,
            project: &str,
            id: i64,
        ) -> Result<(), StoreError> {
            crate::projects::delete_label(tx, now, &test_actor(tx), project, id)
        }
    }

    pub(crate) mod issues {
        pub(crate) use crate::issues::*;

        use rusqlite::Transaction;

        use super::test_actor;
        use crate::StoreError;

        pub(crate) fn create_issue(
            tx: &Transaction<'_>,
            now: i64,
            project_key: &str,
            new: NewIssue,
        ) -> Result<IssueDetail, StoreError> {
            crate::issues::create_issue(tx, now, &test_actor(tx), project_key, new)
        }

        pub(crate) fn update_issue(
            tx: &Transaction<'_>,
            now: i64,
            project_key: &str,
            number: i64,
            patch: IssuePatch,
        ) -> Result<IssueDetail, StoreError> {
            crate::issues::update_issue(tx, now, &test_actor(tx), project_key, number, patch)
        }

        pub(crate) fn move_issue(
            tx: &Transaction<'_>,
            now: i64,
            project_key: &str,
            number: i64,
            target: MoveTarget,
        ) -> Result<IssueDetail, StoreError> {
            crate::issues::move_issue(tx, now, &test_actor(tx), project_key, number, target)
        }

        pub(crate) fn archive_issue(
            tx: &Transaction<'_>,
            now: i64,
            project_key: &str,
            number: i64,
        ) -> Result<IssueDetail, StoreError> {
            crate::issues::archive_issue(tx, now, &test_actor(tx), project_key, number)
        }

        pub(crate) fn unarchive_issue(
            tx: &Transaction<'_>,
            now: i64,
            project_key: &str,
            number: i64,
        ) -> Result<IssueDetail, StoreError> {
            crate::issues::unarchive_issue(tx, now, &test_actor(tx), project_key, number)
        }
    }

    pub(crate) mod initiatives {
        pub(crate) use crate::initiatives::*;

        use rusqlite::Transaction;

        use super::test_actor;
        use crate::StoreError;

        pub(crate) fn create_initiative(
            tx: &Transaction<'_>,
            now: i64,
            project_key: &str,
            new: NewInitiative,
        ) -> Result<InitiativeView, StoreError> {
            crate::initiatives::create_initiative(tx, now, &test_actor(tx), project_key, new)
        }

        pub(crate) fn update_initiative(
            tx: &Transaction<'_>,
            now: i64,
            project_key: &str,
            id: i64,
            patch: InitiativePatch,
        ) -> Result<InitiativeView, StoreError> {
            crate::initiatives::update_initiative(tx, now, &test_actor(tx), project_key, id, patch)
        }

        pub(crate) fn delete_initiative(
            tx: &Transaction<'_>,
            now: i64,
            project_key: &str,
            id: i64,
        ) -> Result<(), StoreError> {
            crate::initiatives::delete_initiative(tx, now, &test_actor(tx), project_key, id)
        }
    }

    pub(crate) mod documents {
        pub(crate) use crate::documents::*;

        use rusqlite::Transaction;

        use super::test_actor;
        use crate::StoreError;

        pub(crate) fn create_document(
            tx: &Transaction<'_>,
            now: i64,
            project_key: &str,
            new: NewDocument,
        ) -> Result<DocumentDetail, StoreError> {
            crate::documents::create_document(tx, now, &test_actor(tx), project_key, new)
        }

        pub(crate) fn update_document(
            tx: &Transaction<'_>,
            now: i64,
            project_key: &str,
            id: i64,
            patch: DocumentPatch,
        ) -> Result<DocumentDetail, StoreError> {
            crate::documents::update_document(tx, now, &test_actor(tx), project_key, id, patch)
        }

        pub(crate) fn move_document(
            tx: &Transaction<'_>,
            now: i64,
            project_key: &str,
            id: i64,
            target: DocumentMove,
        ) -> Result<DocumentDetail, StoreError> {
            crate::documents::move_document(tx, now, &test_actor(tx), project_key, id, target)
        }

        pub(crate) fn archive_document(
            tx: &Transaction<'_>,
            now: i64,
            project_key: &str,
            id: i64,
        ) -> Result<DocumentDetail, StoreError> {
            crate::documents::archive_document(tx, now, &test_actor(tx), project_key, id)
        }

        pub(crate) fn unarchive_document(
            tx: &Transaction<'_>,
            now: i64,
            project_key: &str,
            id: i64,
        ) -> Result<DocumentDetail, StoreError> {
            crate::documents::unarchive_document(tx, now, &test_actor(tx), project_key, id)
        }

        pub(crate) fn restore_revision(
            tx: &Transaction<'_>,
            now: i64,
            project_key: &str,
            id: i64,
            number: i64,
        ) -> Result<DocumentDetail, StoreError> {
            crate::documents::restore_revision(
                tx,
                now,
                &test_actor(tx),
                project_key,
                id,
                number,
                None,
            )
        }

        pub(crate) fn add_link(
            tx: &Transaction<'_>,
            now: i64,
            project_key: &str,
            id: i64,
            target: DocumentTarget,
        ) -> Result<DocumentLink, StoreError> {
            crate::documents::add_link(tx, now, &test_actor(tx), project_key, id, target)
        }

        pub(crate) fn remove_link(
            tx: &Transaction<'_>,
            now: i64,
            project_key: &str,
            id: i64,
            link_id: i64,
        ) -> Result<(), StoreError> {
            crate::documents::remove_link(tx, now, &test_actor(tx), project_key, id, link_id)
        }
    }

    pub(crate) mod links {
        pub(crate) use crate::links::*;

        use rusqlite::Transaction;

        use super::test_actor;
        use crate::StoreError;

        pub(crate) fn add_link(
            tx: &Transaction<'_>,
            now: i64,
            project_key: &str,
            from: i64,
            to: i64,
            kind: LinkKind,
        ) -> Result<Link, StoreError> {
            crate::links::add_link(tx, now, &test_actor(tx), project_key, from, to, kind)
        }

        pub(crate) fn remove_link(
            tx: &Transaction<'_>,
            now: i64,
            project_key: &str,
            link_id: i64,
        ) -> Result<(), StoreError> {
            crate::links::remove_link(tx, now, &test_actor(tx), project_key, link_id)
        }
    }
}

#[cfg(test)]
mod tests_0002;
#[cfg(test)]
mod tests_0003;
#[cfg(test)]
mod tests_0004;
#[cfg(test)]
mod tests_0005;
#[cfg(test)]
mod tests_0006;
#[cfg(test)]
mod tests_0007;
#[cfg(test)]
mod tests_0008;
#[cfg(test)]
mod tests_0009;
#[cfg(test)]
mod tests_0010;
#[cfg(test)]
mod tests_0011;
#[cfg(test)]
mod tests_0012;
#[cfg(test)]
mod tests_0013;
#[cfg(test)]
mod tests_0014;
#[cfg(test)]
mod tests_0015;
#[cfg(test)]
mod tests_0016;
#[cfg(test)]
mod tests_0017;
#[cfg(test)]
mod tests_0018;
#[cfg(test)]
mod tests_0019;
#[cfg(test)]
mod tests_0020;
#[cfg(test)]
mod tests_0028;
#[cfg(test)]
mod tests_0040;
#[cfg(test)]
mod tests_0066;
#[cfg(test)]
mod tests_actor;
#[cfg(test)]
mod tests_agents;
#[cfg(test)]
mod tests_areas;
#[cfg(test)]
mod tests_artifact_retention;
#[cfg(test)]
mod tests_artifact_review;
#[cfg(test)]
mod tests_artifacts;
#[cfg(test)]
mod tests_auth;
#[cfg(test)]
mod tests_automations;
#[cfg(test)]
mod tests_blocker_hold;
#[cfg(test)]
mod tests_card_review;
#[cfg(test)]
mod tests_changes;
#[cfg(test)]
mod tests_comments;
#[cfg(test)]
mod tests_contexts;
#[cfg(test)]
mod tests_coordinator;
#[cfg(test)]
mod tests_coordinator_rules;
#[cfg(test)]
mod tests_cycle_check;
#[cfg(test)]
mod tests_cycle_tree;
#[cfg(test)]
mod tests_cycles;
#[cfg(test)]
mod tests_dashboard;
#[cfg(test)]
mod tests_dashboards;
#[cfg(test)]
mod tests_documents;
#[cfg(test)]
mod tests_events;
#[cfg(test)]
mod tests_extensions;
#[cfg(test)]
mod tests_gates;
#[cfg(test)]
mod tests_graph;
#[cfg(test)]
mod tests_idea_conversion;
#[cfg(test)]
mod tests_idea_evaluation;
#[cfg(test)]
mod tests_idea_initiative;
#[cfg(test)]
mod tests_idea_planning;
#[cfg(test)]
mod tests_idea_replanning;
#[cfg(test)]
mod tests_idea_state;
#[cfg(test)]
mod tests_idea_tracing;
#[cfg(test)]
mod tests_ideas;
#[cfg(test)]
mod tests_import;
#[cfg(test)]
mod tests_inbox;
#[cfg(test)]
mod tests_initiative_cards;
#[cfg(test)]
mod tests_initiatives;
#[cfg(test)]
mod tests_intake;
#[cfg(test)]
mod tests_integration;
#[cfg(test)]
mod tests_invariants;
#[cfg(test)]
mod tests_issues;
#[cfg(test)]
mod tests_links;
#[cfg(test)]
mod tests_move_gates;
#[cfg(test)]
mod tests_move_rules;
#[cfg(test)]
mod tests_notes;
#[cfg(test)]
mod tests_own_card;
#[cfg(test)]
mod tests_parents;
#[cfg(test)]
mod tests_plans;
#[cfg(test)]
mod tests_preferences;
#[cfg(test)]
mod tests_prompt;
#[cfg(test)]
mod tests_proposal_state;
#[cfg(test)]
mod tests_remote_runs;
#[cfg(test)]
mod tests_removal;
#[cfg(test)]
mod tests_request_log;
#[cfg(test)]
mod tests_retention;
#[cfg(test)]
mod tests_review_comments;
#[cfg(test)]
mod tests_review_gate;
#[cfg(test)]
mod tests_review_setting;
#[cfg(test)]
mod tests_reviewer_agent;
#[cfg(test)]
mod tests_reviews;
#[cfg(test)]
mod tests_rules;
#[cfg(test)]
mod tests_run_continue;
#[cfg(test)]
mod tests_run_list;
#[cfg(test)]
mod tests_run_restart;
#[cfg(test)]
mod tests_runs;
#[cfg(test)]
mod tests_search;
#[cfg(test)]
mod tests_settings;
#[cfg(test)]
mod tests_team_upgrade;
#[cfg(test)]
mod tests_teams;
#[cfg(test)]
mod tests_test_definitions;
#[cfg(test)]
mod tests_triage;
#[cfg(test)]
mod tests_unfinished;
#[cfg(test)]
mod tests_validation_gate;
#[cfg(test)]
mod tests_validation_policy;
#[cfg(test)]
mod tests_validation_runs;
#[cfg(test)]
mod tests_validation_triggers;
#[cfg(test)]
mod tests_validation_upgrade;
#[cfg(test)]
mod tests_webhooks;
#[cfg(test)]
mod tests_workers;
#[cfg(test)]
mod tests_workflow_checks;
#[cfg(test)]
mod tests_workflow_engine;
#[cfg(test)]
mod tests_workflow_templates;
#[cfg(test)]
mod tests_workflows;
#[cfg(test)]
mod tests_write_limit;
pub mod triage;

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        (dir, path)
    }

    fn applied_rows(path: &Path) -> Vec<(i64, String, i64)> {
        let conn = Connection::open(path).unwrap();
        let mut stmt = conn
            .prepare("SELECT version, name, applied_at FROM schema_version ORDER BY version")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[tokio::test]
    async fn fresh_database_is_migrated_to_latest() {
        let (_dir, path) = temp_db();
        let store = Store::open(&path).unwrap();
        assert_eq!(store.schema_version(), latest_version());
        store.close().await;

        let rows = applied_rows(&path);
        assert_eq!(rows.len() as i64, latest_version());
        assert_eq!(rows.last().unwrap().0, latest_version());

        let conn = Connection::open(&path).unwrap();
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        for expected in ["user", "project", "column", "issue_type", "issue", "event"] {
            assert!(
                tables.iter().any(|t| t == expected),
                "missing table {expected}"
            );
        }
    }

    /// Runs in a child told to flush, so it sees what the product applies.
    #[tokio::test]
    async fn pragmas_are_applied() {
        if std::env::var_os("AURORA_TEST_FLUSH").is_none() {
            let run = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["tests::pragmas_are_applied", "--exact"])
                .env("AURORA_TEST_FLUSH", "1")
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&run.stdout);
            assert!(run.status.success(), "{said}");
            assert!(said.contains("1 passed"), "{said}");
            return;
        }
        let (_dir, path) = temp_db();
        let store = Store::open(&path).unwrap();
        let (mode, fk, sync) = store
            .write(|tx| {
                Ok((
                    tx.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))?,
                    tx.query_row("PRAGMA foreign_keys", [], |r| r.get::<_, i64>(0))?,
                    tx.query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0))?,
                ))
            })
            .await
            .unwrap();
        assert_eq!(mode, "wal");
        assert_eq!(fk, 1);
        assert_eq!(sync, 2);
        let (fk, sync) = store
            .read(|c| {
                Ok((
                    c.query_row("PRAGMA foreign_keys", [], |r| r.get::<_, i64>(0))?,
                    c.query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0))?,
                ))
            })
            .await
            .unwrap();
        assert_eq!((fk, sync), (1, 2));
        store.close().await;
    }

    #[tokio::test]
    async fn reopening_applies_nothing() {
        let (_dir, path) = temp_db();
        Store::open(&path).unwrap().close().await;
        let before = applied_rows(&path);

        let store = Store::open(&path).unwrap();
        assert_eq!(store.schema_version(), latest_version());
        store.close().await;

        assert_eq!(applied_rows(&path), before);
    }

    #[tokio::test]
    async fn newer_database_is_refused() {
        let (_dir, path) = temp_db();
        Store::open(&path).unwrap().close().await;
        let newer = latest_version() + 1;
        Connection::open(&path)
            .unwrap()
            .execute(
                "INSERT INTO schema_version (version, name, applied_at) VALUES (?1, 'future', 0)",
                [newer],
            )
            .unwrap();

        let err = Store::open(&path).err().expect("open must fail");
        assert!(
            matches!(err, StoreError::DatabaseTooNew { found, supported }
                if found == newer && supported == latest_version()),
            "unexpected error: {err}"
        );
        assert!(err.to_string().contains("newer than this binary"));
    }

    #[tokio::test]
    async fn write_is_visible_to_reader() {
        let (_dir, path) = temp_db();
        let store = Store::open(&path).unwrap();
        store
            .write(|tx| {
                tx.execute(
                    "INSERT INTO project (key, name, created) VALUES ('TRK', 'Tracker', 1)",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let name: String = store
            .read(|c| {
                Ok(
                    c.query_row("SELECT name FROM project WHERE key = 'TRK'", [], |r| {
                        r.get(0)
                    })?,
                )
            })
            .await
            .unwrap();
        assert_eq!(name, "Tracker");
        store.close().await;
    }

    #[tokio::test]
    async fn failed_or_panicking_write_rolls_back_and_writer_survives() {
        let (_dir, path) = temp_db();
        let store = Store::open(&path).unwrap();
        let insert = |tx: &Transaction<'_>| {
            tx.execute(
                "INSERT INTO project (key, name, created) VALUES ('A', 'A', 1)",
                [],
            )
        };
        let failed = store
            .write(move |tx| {
                insert(tx)?;
                Err::<(), _>(StoreError::Closed)
            })
            .await;
        assert!(matches!(failed, Err(StoreError::Closed)));
        let panicked = store
            .write(move |tx| {
                insert(tx)?;
                panic!("boom");
                #[allow(unreachable_code)]
                Ok(())
            })
            .await;
        assert!(matches!(panicked, Err(StoreError::Panicked)));

        let count: i64 = store
            .read(|c| Ok(c.query_row("SELECT COUNT(*) FROM project", [], |r| r.get(0))?))
            .await
            .unwrap();
        assert_eq!(count, 0);
        store.write(move |tx| Ok(insert(tx)?)).await.unwrap();
        store.close().await;
    }

    #[tokio::test]
    async fn event_rows_cannot_be_updated_or_deleted() {
        let (_dir, path) = temp_db();
        let store = Store::open(&path).unwrap();
        store
            .write(|tx| {
                tx.execute(
                    "INSERT INTO event (time, entity_kind, entity_id, kind, payload_json)
                     VALUES (1, 'issue', 1, 'created', '{}')",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let update = store
            .write(|tx| Ok(tx.execute("UPDATE event SET kind = 'x'", [])?))
            .await;
        let delete = store
            .write(|tx| Ok(tx.execute("DELETE FROM event", [])?))
            .await;
        for result in [update, delete] {
            let err = result.expect_err("mutation must be rejected");
            assert!(err.to_string().contains("append-only"), "unexpected: {err}");
        }
        let count: i64 = store
            .read(|c| Ok(c.query_row("SELECT COUNT(*) FROM event", [], |r| r.get(0))?))
            .await
            .unwrap();
        assert_eq!(count, 1);
        store.close().await;
    }

    fn lenient() -> OpenOptions {
        OpenOptions {
            allow_unsafe_location: true,
            ..OpenOptions::default()
        }
    }

    async fn filled_db(path: &Path) {
        let store = Store::open(path).unwrap();
        store
            .write(|tx| {
                tx.execute_batch(
                    "CREATE TABLE filler (id INTEGER PRIMARY KEY, pad TEXT);
                     WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000)
                     INSERT INTO filler (pad) SELECT hex(randomblob(64)) FROM n;",
                )?;
                Ok(())
            })
            .await
            .unwrap();
        store.close().await;
    }

    fn corrupt(path: &Path) {
        let mut bytes = std::fs::read(path).unwrap();
        assert!(bytes.len() > 4096 * 4, "database too small to corrupt");
        let end = bytes.len().min(4096 + 16384);
        bytes[4096..end].fill(0xAB);
        std::fs::write(path, bytes).unwrap();
    }

    #[tokio::test]
    async fn fresh_database_passes_quick_check_and_leaves_no_marker_after_close() {
        let (_dir, path) = temp_db();
        let store = Store::open(&path).unwrap();
        let report = store.open_report();
        assert_eq!(report.integrity_check, IntegrityCheck::Quick);
        assert!(!report.unclean_shutdown);
        assert_eq!(report.backup_dir, default_backup_dir(&path));
        assert!(marker_path(&path).exists());
        store.close().await;
        assert!(!marker_path(&path).exists());
    }

    #[tokio::test]
    async fn leftover_marker_triggers_the_full_check() {
        let (_dir, path) = temp_db();
        filled_db(&path).await;
        std::fs::write(marker_path(&path), "pid 0").unwrap();

        let store = Store::open(&path).unwrap();
        assert!(store.open_report().unclean_shutdown);
        assert_eq!(store.open_report().integrity_check, IntegrityCheck::Full);
        assert!(marker_path(&path).exists(), "marker is recreated");
        store.close().await;
        assert!(!marker_path(&path).exists());

        let store = Store::open(&path).unwrap();
        assert_eq!(store.open_report().integrity_check, IntegrityCheck::Quick);
        store.close().await;
    }

    #[tokio::test]
    async fn a_marker_the_caller_claimed_is_not_an_unclean_shutdown() {
        let (_dir, path) = temp_db();
        filled_db(&path).await;
        std::fs::write(marker_path(&path), "pid 0 offline command").unwrap();

        let options = OpenOptions {
            marker_claimed: true,
            ..OpenOptions::default()
        };
        let store = Store::open_with(&path, &options).unwrap();
        assert!(!store.open_report().unclean_shutdown);
        assert_eq!(store.open_report().integrity_check, IntegrityCheck::Quick);
        store.close().await;
        assert!(!marker_path(&path).exists());
    }

    #[tokio::test]
    async fn corrupted_database_is_refused_without_backup() {
        let (_dir, path) = temp_db();
        filled_db(&path).await;
        corrupt(&path);

        let err = Store::open(&path).err().expect("open must fail");
        assert!(
            matches!(err, StoreError::IntegrityCheckFailed { check: "quick", .. }),
            "unexpected error: {err}"
        );
        let text = err.to_string();
        assert!(text.contains("refusing to start"), "{text}");
        assert!(text.contains("No backup was found"), "{text}");
        let expected_dir = default_backup_dir(&path);
        assert!(text.contains(&expected_dir.display().to_string()), "{text}");
        assert!(!marker_path(&path).exists(), "no marker for a refused db");
    }

    #[tokio::test]
    async fn corrupted_database_after_unclean_shutdown_fails_the_full_check() {
        let (_dir, path) = temp_db();
        filled_db(&path).await;
        corrupt(&path);
        std::fs::write(marker_path(&path), "pid 0").unwrap();
        let err = Store::open(&path).err().expect("open must fail");
        assert!(
            matches!(err, StoreError::IntegrityCheckFailed { check: "full", .. }),
            "unexpected error: {err}"
        );
        assert!(marker_path(&path).exists(), "evidence of the crash stays");
    }

    #[tokio::test]
    async fn hint_names_the_newest_backup() {
        let (dir, path) = temp_db();
        filled_db(&path).await;
        corrupt(&path);

        let backups = dir.path().join("my-backups");
        std::fs::create_dir(&backups).unwrap();
        let old = backups.join("old.db");
        let new = backups.join("new.db");
        std::fs::write(&old, "old").unwrap();
        std::fs::write(&new, "new").unwrap();
        std::fs::write(backups.join("newest-but-not-db.txt"), "x").unwrap();
        let long_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();

        let options = OpenOptions {
            backup_dir: Some(backups),
            ..OpenOptions::default()
        };
        let err = Store::open_with(&path, &options)
            .err()
            .expect("open must fail");
        let text = err.to_string();
        assert!(text.contains("new.db"), "{text}");
        assert!(!text.contains("old.db"), "{text}");
        assert!(!text.contains("No backup was found"), "{text}");
    }

    #[test]
    fn synced_folder_names_are_refused() {
        for bad in [
            "C:/Users/me/OneDrive/aurora.db",
            "C:/Users/me/OneDrive - Contoso/data/aurora.db",
            "/home/me/Dropbox/aurora.db",
            "D:/Google Drive/x/aurora.db",
            "/Users/me/iCloud Drive/aurora.db",
        ] {
            assert!(synced_folder_reason(Path::new(bad)).is_some(), "{bad}");
        }
        for good in ["C:/data/aurora.db", "/var/lib/aurora/aurora.db"] {
            assert!(synced_folder_reason(Path::new(good)).is_none(), "{good}");
        }
    }

    #[tokio::test]
    async fn unsafe_location_is_refused_unless_overridden() {
        let dir = tempfile::tempdir().unwrap();
        let synced = dir.path().join("OneDrive");
        std::fs::create_dir(&synced).unwrap();
        let path = synced.join("test.db");

        let err = Store::open(&path).err().expect("open must fail");
        assert!(matches!(err, StoreError::UnsafeLocation { .. }), "{err}");
        assert!(err.to_string().contains("cloud-synced"), "{err}");

        let store = Store::open_with(&path, &lenient()).unwrap();
        assert!(store.open_report().unsafe_location_overridden.is_some());
        store.close().await;
    }

    #[cfg(windows)]
    #[test]
    fn unc_paths_are_network_locations() {
        assert!(unsafe_reason(Path::new(r"\\server\share\aurora.db")).is_some());
    }

    #[tokio::test]
    async fn write_after_close_fails() {
        let (_dir, path) = temp_db();
        let store = Store::open(&path).unwrap();
        store.close().await;
        let result = store.write(|_| Ok(())).await;
        assert!(matches!(result, Err(StoreError::Closed)));
    }

    // ---- backup before migrating ----

    const V2: Migration = Migration {
        version: 2,
        name: "extra",
        sql: "CREATE TABLE extra_a (x INTEGER);
              INSERT INTO extra_a VALUES (1);
              CREATE TABLE extra_b (y INTEGER);",
    };

    fn with_v2() -> [Migration; 2] {
        [migrations::MIGRATIONS[0], V2]
    }

    async fn old_db_with_data(path: &Path) {
        let store = Store::open_with_migrations(
            path,
            &OpenOptions::default(),
            &migrations::MIGRATIONS[..1],
        )
        .unwrap();
        store
            .write(|tx| {
                tx.execute(
                    "INSERT INTO project (key, name, created) VALUES ('OLD', 'Old data', 1)",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        store.close().await;
    }

    fn db_files(dir: &Path) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "db"))
            .collect();
        files.sort();
        files
    }

    fn version_of(conn: &Connection) -> i64 {
        conn.query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
            .unwrap()
    }

    fn project_names(conn: &Connection) -> Vec<String> {
        conn.prepare("SELECT name FROM project ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[tokio::test]
    async fn pending_migration_is_preceded_by_a_verified_backup() {
        let (_dir, path) = temp_db();
        old_db_with_data(&path).await;

        let store =
            Store::open_with_migrations(&path, &OpenOptions::default(), &with_v2()).unwrap();
        assert_eq!(store.schema_version(), 2);
        let taken = store.open_report().backup.clone().expect("backup taken");
        store.close().await;

        let backups = db_files(&default_backup_dir(&path));
        assert_eq!(backups, vec![taken.clone()]);
        let name = taken.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("test-v1-") && name.ends_with("Z.db"),
            "{name}"
        );
        // The backup and the record of its verification, nothing else.
        assert_eq!(
            std::fs::read_dir(default_backup_dir(&path))
                .unwrap()
                .count(),
            2
        );
        let record: serde_json::Value = serde_json::from_slice(
            &std::fs::read(format!("{}.verified.json", taken.display())).unwrap(),
        )
        .unwrap();
        assert_eq!(record["verified"], true);
        assert_eq!(record["bytes"], std::fs::metadata(&taken).unwrap().len());

        let copy = Connection::open(&taken).unwrap();
        assert_eq!(version_of(&copy), 1);
        assert_eq!(project_names(&copy), ["Old data"]);
        let extra: i64 = copy
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'extra_%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(extra, 0);

        let live = Connection::open(&path).unwrap();
        assert_eq!(version_of(&live), 2);
        assert_eq!(project_names(&live), ["Old data"]);
    }

    #[tokio::test]
    async fn fresh_or_current_database_makes_no_backup() {
        let (_dir, path) = temp_db();
        let store = Store::open(&path).unwrap();
        assert!(store.open_report().backup.is_none());
        store.close().await;
        assert!(!default_backup_dir(&path).exists());

        let store = Store::open(&path).unwrap();
        assert!(store.open_report().backup.is_none());
        store.close().await;
        assert!(!default_backup_dir(&path).exists());
    }

    #[tokio::test]
    async fn failing_backup_refuses_start_and_migrates_nothing() {
        let (_dir, path) = temp_db();
        old_db_with_data(&path).await;
        let blocked = default_backup_dir(&path);
        std::fs::write(&blocked, "not a folder").unwrap();

        let err = Store::open_with_migrations(&path, &OpenOptions::default(), &with_v2())
            .err()
            .expect("open must fail");
        assert!(matches!(err, StoreError::BackupFailed { .. }), "{err}");
        let text = err.to_string();
        assert!(text.contains(&blocked.display().to_string()), "{text}");
        assert!(text.contains("nothing was migrated"), "{text}");
        assert!(!marker_path(&path).exists());

        let conn = Connection::open(&path).unwrap();
        assert_eq!(version_of(&conn), 1);
        let extra: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'extra_%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(extra, 0);
    }

    #[tokio::test]
    async fn leftover_tmp_is_ignored_by_the_hint_and_removed_by_the_next_backup() {
        let (_dir, path) = temp_db();
        old_db_with_data(&path).await;
        let backups = default_backup_dir(&path);
        std::fs::create_dir(&backups).unwrap();
        let tmp = backups.join("test-v1-20200101T000000Z.db.tmp");
        std::fs::write(&tmp, "half written").unwrap();

        let hint = integrity::recovery_hint(&backups);
        assert!(hint.contains("No backup was found"), "{hint}");
        assert!(!hint.contains("20200101"), "{hint}");

        let store =
            Store::open_with_migrations(&path, &OpenOptions::default(), &with_v2()).unwrap();
        store.close().await;
        assert!(!tmp.exists());
        assert_eq!(db_files(&backups).len(), 1);
        // The backup and its verification record; the leftover is gone.
        assert_eq!(std::fs::read_dir(&backups).unwrap().count(), 2);
    }

    const KILL_DB: &str = "AURORA_KILL_HELPER_DB";
    const KILL_HELPER: &str = "tests::kill_helper_aborts_mid_migration";

    /// Runs only as the child of `process_death_mid_migration_leaves_a_clean_database`.
    #[test]
    fn kill_helper_aborts_mid_migration() {
        let Ok(path) = std::env::var(KILL_DB) else {
            return;
        };
        let _ = Store::open_with_migrations(path, &OpenOptions::default(), &with_v2());
        // Reaching this line means the failpoint did not fire.
    }

    #[tokio::test]
    async fn process_death_mid_migration_leaves_a_clean_database() {
        let (_dir, path) = temp_db();
        old_db_with_data(&path).await;

        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([KILL_HELPER, "--exact", "--test-threads=1", "--nocapture"])
            .env(KILL_DB, &path)
            .env("AURORA_TEST_FAILPOINT", "mid_migration")
            .status()
            .unwrap();
        assert!(!status.success(), "child must die abnormally, got {status}");
        assert!(marker_path(&path).exists(), "the crash leaves the marker");

        let store =
            Store::open_with_migrations(&path, &OpenOptions::default(), &with_v2()).unwrap();
        let report = store.open_report();
        assert!(report.unclean_shutdown);
        assert_eq!(report.integrity_check, IntegrityCheck::Full);
        assert_eq!(store.schema_version(), 2);
        store.close().await;

        let rows = applied_rows(&path);
        assert_eq!(
            rows.iter().map(|r| r.0).collect::<Vec<_>>(),
            [1, 2],
            "version 2 recorded exactly once"
        );
        let conn = Connection::open(&path).unwrap();
        let a_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM extra_a", [], |r| r.get(0))
            .unwrap();
        assert_eq!(a_rows, 1, "the migration ran once, in one piece");
        conn.query_row("SELECT COUNT(*) FROM extra_b", [], |r| r.get::<_, i64>(0))
            .unwrap();
        assert_eq!(project_names(&conn), ["Old data"]);

        let backups = db_files(&default_backup_dir(&path));
        assert!(
            !backups.is_empty(),
            "a backup from before the attempt exists"
        );
        for backup in backups {
            let copy = Connection::open(&backup).unwrap();
            assert_eq!(version_of(&copy), 1);
            assert_eq!(project_names(&copy), ["Old data"]);
        }
    }

    fn wal_len(path: &Path) -> u64 {
        std::fs::metadata(sibling(path, "-wal")).map_or(0, |m| m.len())
    }

    #[tokio::test]
    async fn close_drains_queued_writes_checkpoints_and_removes_marker() {
        let (_dir, path) = temp_db();
        let store = Store::open(&path).unwrap();
        let mut tasks = Vec::new();
        for i in 0..20 {
            let store = store.clone();
            tasks.push(tokio::spawn(async move {
                store
                    .write(move |tx| {
                        if i == 0 {
                            // Lets the others queue up behind this one.
                            std::thread::sleep(Duration::from_millis(100));
                        }
                        tx.execute(
                            "INSERT INTO project (key, name, created) VALUES (?1, 'P', 1)",
                            [format!("K{i}")],
                        )?;
                        Ok(())
                    })
                    .await
            }));
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        store.close().await;
        for task in tasks {
            task.await.unwrap().unwrap();
        }

        assert_eq!(wal_len(&path), 0, "the WAL is truncated by close");
        assert!(!marker_path(&path).exists());

        let store = Store::open(&path).unwrap();
        let report = store.open_report();
        assert!(!report.unclean_shutdown);
        assert_eq!(report.integrity_check, IntegrityCheck::Quick);
        let count: i64 = store
            .read(|c| Ok(c.query_row("SELECT COUNT(*) FROM project", [], |r| r.get(0))?))
            .await
            .unwrap();
        assert_eq!(count, 20);
        store.close().await;
    }

    #[tokio::test]
    async fn panicking_write_leaves_no_lock_or_state_behind() {
        let (_dir, path) = temp_db();
        let store = Store::open(&path).unwrap();
        let panicked = store
            .write(|tx| {
                tx.execute(
                    "INSERT INTO project (key, name, created) VALUES ('P', 'P', 1)",
                    [],
                )?;
                if tx.is_autocommit() {
                    unreachable!();
                }
                panic!("boom");
                #[allow(unreachable_code)]
                Ok(())
            })
            .await;
        assert!(matches!(panicked, Err(StoreError::Panicked)));

        let count: i64 = store
            .read(|c| Ok(c.query_row("SELECT COUNT(*) FROM project", [], |r| r.get(0))?))
            .await
            .unwrap();
        assert_eq!(count, 0, "the panicking write was rolled back");
        store
            .write(|tx| {
                tx.execute(
                    "INSERT INTO project (key, name, created) VALUES ('P', 'P', 1)",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let count: i64 = store
            .read(|c| Ok(c.query_row("SELECT COUNT(*) FROM project", [], |r| r.get(0))?))
            .await
            .unwrap();
        assert_eq!(count, 1);
        store.close().await;
        assert!(!marker_path(&path).exists());
    }
}
