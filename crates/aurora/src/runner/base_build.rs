//! Carrying out a build of a team's base (`aurora_store::team_base_build`):
//! the process of a run without a card. It starts in the folder the team's
//! base lives in, reads a throwaway checkout of the project's current commit,
//! and gets no key to the tracker.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aurora_exec::platform;
use aurora_exec::vcs::{Provider, RevisionId};
use aurora_store::auth::Principal;
use aurora_store::projects::Rejection;
use aurora_store::remote_base_builds;
use aurora_store::runs::{OUTPUT_TAIL_BYTES, Usage};
use aurora_store::rusqlite::Transaction;
use aurora_store::team_base_build::{self as builds, Build, End, Plan};
use aurora_store::teams::Named;
use aurora_store::{StoreError, now_millis};
use tokio::sync::watch;

use super::{
    Control, READER_GRACE, Runner, SHUTDOWN_WAIT, SharedTail, Sink, Stop, Tail, adapter, drain,
    finish_transcript, limit_text, lock, process_identity, pump, reap, spawn, usage,
};
use crate::gitwork::{self, Git};
use crate::transcript::{self, Scrubber, Stream, TranscriptWriter};

const FINISH_ATTEMPTS: u32 = 5;

/// What a build is told after its message about where its checkout is;
/// `{commit}` and `{checkout}` are filled in by whoever makes the checkout.
pub(crate) fn where_note() -> &'static str {
    "\n## Where the project is\nA checkout of the project at commit {commit} is in \
     `{checkout}`. It is removed after this session, so name folders in your map relative to \
     it.\n"
}

/// Where the transcript of a build is kept.
pub(crate) fn transcript_path(data_dir: &Path, id: i64) -> PathBuf {
    data_dir.join("transcripts").join(format!("base-{id}.log"))
}

fn checkouts(data_dir: &Path) -> PathBuf {
    data_dir.join("bases")
}

/// What a build reported, however it ended.
struct Ran {
    end: End,
    usage: Option<Usage>,
    exit_code: Option<i64>,
}

impl Ran {
    fn without_process(end: End) -> Ran {
        Ran {
            end,
            usage: None,
            exit_code: None,
        }
    }
}

impl Runner {
    /// Records a build in `tx`, refusing one that cannot be done. Start the
    /// process with [`Runner::launch_base_build`] after the commit.
    pub(crate) fn begin_base_build(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        actor: &Principal,
        project: &str,
        team: &Named,
    ) -> Result<(Build, Option<Plan>), StoreError> {
        let (build, plan) = builds::begin(
            tx,
            now,
            actor,
            project,
            team,
            &self.inner.boot_id,
            &self.limits(),
        )?;
        let agent = match &plan {
            Some(plan) => plan.agent.clone(),
            None => {
                if self.inner.store.public_url().is_none() {
                    return Err(Rejection::Invalid(
                        "this server has no public URL (--public-url), so it hands no work to \
                         workers"
                            .into(),
                    )
                    .into());
                }
                remote_base_builds::agent_and_folder(tx, build.id)?.0
            }
        };
        let claude = agent.private.as_ref().is_some_and(|private| {
            adapter::for_agent(agent.tool.as_deref(), &private.command)
                .is_some_and(|found| found.name == adapter::claude::ADAPTER.name)
        });
        if !claude {
            return Err(Rejection::Invalid(
                "a base can only be built with Claude Code; change the team's program to it first"
                    .into(),
            )
            .into());
        }
        Ok((build, plan))
    }

    pub(crate) fn launch_base_build(&self, id: i64, plan: Plan) {
        if self.stopping() {
            return;
        }
        let (stop, _) = watch::channel(None);
        let (done, _) = watch::channel(false);
        let control = Arc::new(Control {
            stop,
            done,
            pid: AtomicU32::new(0),
        });
        lock(&self.inner.builds).insert(id, control.clone());
        let me = self.clone();
        tokio::spawn(async move {
            let task = {
                let (me, control) = (me.clone(), control.clone());
                tokio::spawn(async move { me.carry_out(id, plan, &control).await })
            };
            if task.await.is_err() {
                tracing::error!(build = id, "the build task ended abnormally");
                let pid = control.pid.load(Ordering::SeqCst);
                if pid != 0 {
                    platform::kill_tree(pid).await;
                }
                let why = End::Failed("internal error: the build task failed".into());
                me.finish_build(id, Ran::without_process(why)).await;
            }
            lock(&me.inner.builds).remove(&id);
            control.done.send_replace(true);
            me.wake();
        });
    }

    /// Ends the process of a build a person canceled and waits a while for its
    /// checkout to be gone.
    pub(crate) async fn stop_base_build(&self, id: i64, actor: i64) {
        let control = lock(&self.inner.builds).get(&id).cloned();
        if let Some(control) = control {
            let mut done = control.done.subscribe();
            control.stop.send_replace(Some(Stop::Cancel(Some(actor))));
            let _ = tokio::time::timeout(super::SETTLE_WAIT, done.wait_for(|d| *d)).await;
        }
    }

    /// Stops every build for a shutdown.
    pub(super) async fn stop_all_builds(&self) {
        let controls: Vec<Arc<Control>> = lock(&self.inner.builds).values().cloned().collect();
        for control in &controls {
            control.stop.send_replace(Some(Stop::Shutdown));
        }
        let all = async {
            for control in &controls {
                let mut done = control.done.subscribe();
                let _ = done.wait_for(|d| *d).await;
            }
        };
        if tokio::time::timeout(SHUTDOWN_WAIT, all).await.is_err() {
            tracing::warn!("some builds of team bases did not stop in time");
        }
        let boot = self.inner.boot_id.clone();
        let marked = self
            .inner
            .store
            .write_background(move |tx| builds::interrupt(tx, now_millis(), &boot, true))
            .await;
        if let Err(err) = marked {
            tracing::error!(error = %err, "could not mark unfinished base builds interrupted");
        }
    }

    /// At start: ends what a previous server left of its builds, marks them
    /// interrupted and removes their checkouts.
    pub(super) async fn reconcile_builds(&self) -> Result<(), StoreError> {
        let boot = self.inner.boot_id.clone();
        let leftovers = self
            .inner
            .store
            .read(move |c| builds::leftovers(c, &boot))
            .await?;
        for left in leftovers {
            let found = reap::reap(left.pid, left.pid_started_at).await;
            tracing::warn!(
                build = left.id, result = %found.note(),
                "a team's base was being built when the server last stopped"
            );
        }
        let boot = self.inner.boot_id.clone();
        self.inner
            .store
            .write_background(move |tx| builds::interrupt(tx, now_millis(), &boot, false))
            .await?;
        let Ok(entries) = std::fs::read_dir(checkouts(&self.inner.config.data_dir)) else {
            return Ok(());
        };
        for entry in entries.flatten() {
            let Some(id) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
                continue;
            };
            let found = self
                .inner
                .store
                .read(move |c| builds::checkout_of(c, id))
                .await?;
            if let Some((repo, false)) = found {
                discard(&self.inner.git, id, Path::new(&repo), &entry.path()).await;
            }
        }
        Ok(())
    }

    async fn carry_out(&self, id: i64, plan: Plan, control: &Control) {
        let repo = PathBuf::from(&plan.repo);
        let checkout = checkouts(&self.inner.config.data_dir).join(id.to_string());
        let mut ran = match self.check_out(id, &plan, &repo, &checkout).await {
            Ok(commit) => self.converse(id, &plan, &checkout, &commit, control).await,
            Err(why) => Ran::without_process(End::Failed(why)),
        };
        if let End::Failed(why) = &mut ran.end {
            *why = gitwork::scrub(why, &plan.repo);
        }
        // Before the end is recorded, so an ended build has no checkout.
        if checkout.exists() {
            discard(&self.inner.git, id, &repo, &checkout).await;
        }
        self.finish_build(id, ran).await;
    }

    async fn check_out(
        &self,
        id: i64,
        plan: &Plan,
        repo: &Path,
        checkout: &Path,
    ) -> Result<String, String> {
        let commit = self
            .inner
            .git
            .current_commit(repo, plan.base_branch.as_deref())
            .await
            .map_err(|why| format!("could not read the project's repository: {why}"))?;
        let recorded = commit.clone();
        self.inner
            .store
            .write_background(move |tx| builds::set_commit(tx, id, &recorded))
            .await
            .map_err(|err| format!("could not record the commit: {err}"))?;
        let revision = RevisionId::new(commit.clone()).map_err(|err| err.message)?;
        self.inner
            .git
            .checkout(repo, checkout, &revision, gitwork::TIMEOUT)
            .await
            .map_err(|err| format!("could not check out the project: {}", err.message))?;
        Ok(commit)
    }

    /// Runs the program to its end.
    async fn converse(
        &self,
        id: i64,
        plan: &Plan,
        checkout: &Path,
        commit: &str,
        control: &Control,
    ) -> Ran {
        let failed = |why: String| Ran::without_process(End::Failed(why));
        let Some(private) = plan.agent.private.clone() else {
            return failed("the team's command is not available".into());
        };
        let args = match spawn::context_args(
            &private.command,
            private.args,
            plan.model.as_deref(),
            plan.effort.as_deref(),
        ) {
            Ok(args) => args,
            Err(why) => return failed(why),
        };
        let adapter = adapter::for_agent(plan.agent.tool.as_deref(), &private.command);
        // A build has no key, so its MCP config names no server.
        let mcp = adapter::mcp(adapter, &args, "", "").map(|mcp| adapter::Mcp {
            text: r#"{"mcpServers":{}}"#.to_string(),
            ..mcp
        });
        let data_dir = self.inner.config.data_dir.clone();
        let folder = data_dir
            .join("base-folders")
            .join(format!("{}-{}", plan.team_user_id, plan.project_id));
        let message = format!(
            "{}{}",
            plan.message,
            where_note()
                .replace("{commit}", commit)
                .replace("{checkout}", &checkout.display().to_string())
        );
        let prepared = {
            let (command, project) = (private.command.clone(), plan.project.clone());
            let (checkout, folder) = (checkout.to_path_buf(), folder.clone());
            let spawn_dir = data_dir.join("base-runs");
            let base_url = self.inner.config.listen_url.clone();
            tokio::task::spawn_blocking(move || {
                spawn::prepare(&spawn::Spec {
                    run_id: id,
                    issue: "",
                    project: &project,
                    reason: "manual",
                    message: &message,
                    command: &command,
                    args: &args,
                    work_dir: None,
                    worktree: Some((&checkout, "")),
                    context_dir: Some(&folder),
                    build: None,
                    extra_args: &[],
                    mcp: mcp.as_ref().map(adapter::Mcp::config),
                    data_dir: &spawn_dir,
                    base_url: &base_url,
                    key: "",
                })
            })
            .await
        };
        let spawn::Prepared { mut command, stdin } = match prepared {
            Ok(Ok(prepared)) => prepared,
            Ok(Err(why)) => return failed(why),
            Err(_) => return failed("preparing the process failed unexpectedly".into()),
        };
        let (mut child, contained) = match platform::spawn(&mut command) {
            Ok(spawned) => spawned,
            Err(err) => return failed(format!("could not start the team's command: {err}")),
        };
        let pid = child.id().unwrap_or(0);
        control.pid.store(pid, Ordering::SeqCst);

        let tail: SharedTail = Arc::new(Mutex::new(Tail::new(OUTPUT_TAIL_BYTES)));
        let transcript = TranscriptWriter::create(
            &transcript_path(&data_dir, id),
            self.inner.config.transcript_max_bytes,
            Scrubber::new().repository(&plan.repo),
        )
        .inspect_err(|err| {
            tracing::warn!(build = id, error = %err, "could not create the transcript file");
        })
        .ok();
        let ticker = transcript.clone().map(|writer| {
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(transcript::FLUSH_EVERY).await;
                    writer.tick();
                }
            })
        });
        let sink = |stream| transcript.clone().map(|writer| Sink { writer, stream });
        let feed = Arc::new(usage::Feed::new(adapter));
        let mut readers = Vec::new();
        if let Some(out) = child.stdout.take() {
            readers.push(tokio::spawn(pump(
                out,
                tail.clone(),
                sink(Stream::Out),
                Some(feed.clone()),
            )));
        }
        if let Some(err) = child.stderr.take() {
            readers.push(tokio::spawn(pump(
                err,
                tail.clone(),
                sink(Stream::Err),
                None,
            )));
        }
        if let Some(mut input) = child.stdin.take() {
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                if let Some(text) = stdin {
                    let _ = input.write_all(text.as_bytes()).await;
                }
                let _ = input.shutdown().await;
            });
        }

        let started_at = process_identity(pid);
        let noted = self
            .inner
            .store
            .write_background(move |tx| builds::set_process(tx, id, i64::from(pid), started_at))
            .await;

        let timeout = self
            .inner
            .config
            .options
            .timeout_override
            .unwrap_or_else(|| {
                Duration::from_secs(u64::try_from(plan.agent.timeout_seconds).unwrap_or(3600))
            });
        let timeout = plan
            .agent
            .max_run_seconds
            .and_then(|s| u64::try_from(s).ok())
            .map_or(timeout, |s| timeout.min(Duration::from_secs(s)));
        let max_cost = plan.agent.max_cost_micros;
        let mut stop = control.stop.subscribe();
        let mut code = None;
        let ended: Result<(), End> = match noted {
            Err(err) => Err(End::Failed(format!("could not record the start: {err}"))),
            Ok(false) => Err(End::Canceled("canceled by a person".into())),
            Ok(true) => tokio::select! {
                status = child.wait() => match status {
                    Ok(status) => {
                        code = status.code();
                        if status.success() {
                            Ok(())
                        } else {
                            Err(End::Failed(match code {
                                Some(code) => format!("the program exited with code {code}"),
                                None => "the program was ended by a signal".to_string(),
                            }))
                        }
                    }
                    Err(err) => Err(End::Failed(format!("could not wait for the process: {err}"))),
                },
                () = tokio::time::sleep(timeout) => Err(End::Failed(format!(
                    "the build took longer than {} s",
                    timeout.as_secs()
                ))),
                observed = async {
                    match max_cost {
                        Some(max) => feed.cost_above(max).await,
                        None => std::future::pending().await,
                    }
                } => Err(End::Failed(format!(
                    "stopped by budget limit: reported cost ${:.4}",
                    observed as f64 / 1e6
                ))),
                changed = stop.wait_for(|s| s.is_some()) => Err(match changed.map(|s| *s) {
                    Ok(Some(Stop::Cancel(_))) => End::Canceled("canceled by a person".into()),
                    _ => End::Interrupted("the server stopped during the build".into()),
                }),
            },
        };
        if code.is_some() {
            contained.release();
        } else {
            contained.kill(pid).await;
            let _ = child.kill().await;
            code = child.wait().await.ok().and_then(|status| status.code());
        }
        drain(readers, || lock(&tail).seen(), READER_GRACE).await;
        if let Some(ticker) = &ticker {
            ticker.abort();
        }

        let last = feed.last_words();
        let used = feed.finish();
        let end = match ended {
            Err(End::Failed(why)) => {
                End::Failed(feed.limit_hit().map_or(why, |seen| limit_text(Some(&seen))))
            }
            Err(end) => end,
            Ok(()) if last.error => {
                End::Failed("the program reported that the session ended in an error".into())
            }
            Ok(()) => End::Done {
                session: feed.session(),
                map: last.text,
                tokens: last.context_tokens.or_else(|| {
                    let used = used?;
                    Some(
                        used.input_tokens?
                            .saturating_add(used.output_tokens.unwrap_or(0)),
                    )
                }),
                folder: folder.display().to_string(),
            },
        };
        let marker = match &end {
            End::Done { .. } => None,
            End::Failed(why) | End::Canceled(why) | End::Interrupted(why) => Some(why.clone()),
        };
        finish_transcript(transcript, marker.as_deref()).await;
        Ran {
            end,
            usage: used,
            exit_code: code.map(i64::from),
        }
    }

    async fn finish_build(&self, id: i64, ran: Ran) {
        for attempt in 1..=FINISH_ATTEMPTS {
            let (end, usage, code) = (ran.end.clone(), ran.usage, ran.exit_code);
            let written = self
                .inner
                .store
                .write_background(move |tx| builds::finish(tx, now_millis(), id, end, usage, code))
                .await;
            match written {
                Ok(()) | Err(StoreError::Closed) => return,
                Err(err) => {
                    tracing::warn!(build = id, attempt, error = %err, "could not record the end of a base build");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
        tracing::error!(
            build = id,
            "the end of a base build could not be recorded; the next start marks it interrupted"
        );
    }
}

async fn discard(git: &Git, id: i64, repo: &Path, checkout: &Path) {
    if let Err(err) = git.discard(repo, checkout, gitwork::TIMEOUT).await {
        tracing::warn!(build = id, error = %err.message, "could not remove the build's checkout");
    }
}
