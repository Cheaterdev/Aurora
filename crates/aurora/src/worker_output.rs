//! `POST /worker/runs/{id}/output`: the output a worker streams for a run it
//! holds, appended to the run's transcript through the same
//! [`TranscriptWriter`] a local run uses, so the file format, the cap and the
//! live Output panel do not change.
//!
//! **Offsets.** The worker numbers the bytes it sends from 0 (one count for
//! both streams). The store keeps how many are in the transcript
//! (`output_offset`) and how long the file was right after they were synced
//! (`output_file_bytes`). A batch is placed by its offset: one that is wholly
//! in already is answered without writing (a repeat), one that overlaps has
//! its known start skipped, and one that starts past the known end is refused
//! with the offset the server expects, so the worker resends from there.
//!
//! **Order of a batch.** Under the run's lock: check (in a writer
//! transaction, which also checks the request id) that the worker holds the
//! run; append and sync the file; then record the new offsets in a second
//! transaction, with the request id. A crash between the two leaves bytes in
//! the file the store does not know of: the next writer for the run cuts the
//! file back to `output_file_bytes` first ([`TranscriptWriter::resume`]), and
//! the worker resends them. So a batch is appended once, never twice.
//!
//! **Limits.** The server reads the reported cost from standard output with
//! the same reader as a local run and, when it passes the agent's
//! `max_cost_micros`, asks the worker to stop the run; likewise when the
//! streamed output passes the transcript size cap. The worker hears it in its
//! next poll answer (and in this answer, `cancel_requested`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use aurora_store::agents;
use aurora_store::contexts;
use aurora_store::remote_runs::{self, ServerStop, StopLimit};
use aurora_store::request_log::{self, Replayed, Run};
use aurora_store::runs::{self, TranscriptEnd};
use aurora_store::{Rejection, Store, StoreError, now_millis};
use axum::Extension;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use crate::auth::{Access, no_store};
use crate::idem;
use crate::routes::{ApiError, ApiJson, ApiResult};
use crate::runner::adapter::{self, Adapter};
use crate::runner::base_build;
use crate::runner::usage::Feed;
use crate::transcript::{self, Scrubber, Stream, TranscriptWriter};

/// The most text one batch may carry.
pub const MAX_BATCH_BYTES: usize = 1024 * 1024;

/// The open transcript of a remote run.
pub(crate) struct Open {
    writer: TranscriptWriter,
    /// The file's length after the last sync.
    len: u64,
    feed: Feed,
}

type Slot = Arc<tokio::sync::Mutex<Option<Open>>>;

/// Whose transcript: a run's, or a team base build's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Of {
    Run(i64),
    Build(i64),
}

impl Of {
    fn path(self, store: &Store) -> PathBuf {
        let dir = transcript::data_dir(store);
        match self {
            Of::Run(id) => runs::transcript_path(&dir, id),
            Of::Build(id) => base_build::transcript_path(&dir, id),
        }
    }
}

/// The open transcripts of what workers do, one lock each so that two batches
/// never interleave. Cheap to clone.
#[derive(Clone)]
pub struct Outputs {
    cap: u64,
    runs: Arc<Mutex<HashMap<Of, Slot>>>,
}

impl Outputs {
    /// `cap`: the size cap of one transcript file.
    pub fn new(cap: u64) -> Outputs {
        Outputs {
            cap,
            runs: Arc::default(),
        }
    }

    fn map(&self) -> MutexGuard<'_, HashMap<Of, Slot>> {
        self.runs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn slot(&self, of: Of) -> Slot {
        self.map().entry(of).or_default().clone()
    }

    pub(crate) fn forget(&self, of: Of) {
        self.map().remove(&of);
    }

    /// Closes the transcript of a run the worker is about to finish and says
    /// what it holds: exactly what the store recorded (a tail written after
    /// the last record is cut off). `None` when the worker does not hold the
    /// run or it streamed no output.
    pub(crate) async fn close(
        &self,
        store: &Store,
        worker_id: i64,
        run_id: i64,
        lease_id: &str,
    ) -> Result<Option<TranscriptEnd>, ApiError> {
        let slot = self.slot(Of::Run(run_id));
        let mut open = slot.lock().await;
        let lease = lease_id.to_string();
        let recorded = store
            .read(move |c| {
                if !remote_runs::holds(c, now_millis(), worker_id, run_id, &lease)? {
                    return Ok(None);
                }
                remote_runs::recorded_output(c, run_id)
            })
            .await?;
        let Some(recorded) = recorded else {
            return Ok(None);
        };
        self.seal(store, Of::Run(run_id), &mut open, recorded.file_bytes)
            .await
            .map(Some)
    }

    /// Cuts the transcript to the `file_bytes` the store recorded and syncs
    /// it. `open` is the locked slot of `of`.
    pub(crate) async fn seal(
        &self,
        store: &Store,
        of: Of,
        open: &mut Option<Open>,
        file_bytes: i64,
    ) -> Result<TranscriptEnd, ApiError> {
        let truncated = open.take().is_some_and(|open| open.writer.truncated());
        self.forget(of);
        let path = of.path(store);
        let keep = u64::try_from(file_bytes).unwrap_or(0);
        let end = tokio::task::spawn_blocking(move || -> std::io::Result<TranscriptEnd> {
            let file = std::fs::OpenOptions::new().write(true).open(&path)?;
            if file.metadata()?.len() > keep {
                file.set_len(keep)?;
            }
            file.sync_data()?;
            let bytes = file.metadata()?.len();
            let truncated = truncated || transcript::has_truncation(&path)?;
            Ok(TranscriptEnd {
                bytes: i64::try_from(bytes).unwrap_or(i64::MAX),
                truncated,
            })
        })
        .await
        .map_err(io_failed)?
        .map_err(io_failed)?;
        Ok(end)
    }
}

fn io_failed(err: impl std::fmt::Display) -> ApiError {
    tracing::warn!(error = %err, "could not write a remote run's transcript");
    ApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "the transcript could not be written; send the batch again",
    )
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub(crate) enum StreamCode {
    #[serde(rename = "o")]
    Out,
    #[serde(rename = "e")]
    Err,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OutputBody {
    pub(crate) lease_id: String,
    /// Where `data` starts in the worker's output, in bytes.
    pub(crate) offset: i64,
    /// `o` standard output, `e` standard error.
    pub(crate) stream: StreamCode,
    /// The text; offsets count its UTF-8 bytes.
    pub(crate) data: String,
}

/// Where the transcript stands before a batch.
pub(crate) struct Before {
    pub(crate) offset: i64,
    pub(crate) file_bytes: i64,
    /// When the program started, milliseconds.
    pub(crate) started: Option<i64>,
    pub(crate) adapter: Option<&'static Adapter>,
}

/// A batch placed in the transcript.
pub(crate) struct Placed {
    /// The offset and the file's length to record.
    pub(crate) end: i64,
    pub(crate) file_bytes: i64,
    pub(crate) accepted: usize,
}

/// Appends what is new of a batch to the transcript of `of` and syncs it.
/// `Err` is the answer to send instead. `open` is the locked slot of `of`.
pub(crate) async fn place(
    store: &Store,
    outputs: &Outputs,
    of: Of,
    open: &mut Option<Open>,
    before: Before,
    body: &OutputBody,
) -> ApiResult<Result<Placed, Response>> {
    let len = i64::try_from(body.data.len()).unwrap_or(i64::MAX);
    if body.offset > before.offset {
        return Ok(Err(gap(before.offset)));
    }
    let skip = usize::try_from(before.offset - body.offset).unwrap_or(usize::MAX);
    let fresh = if skip >= body.data.len() {
        ""
    } else if body.data.is_char_boundary(skip) {
        &body.data[skip..]
    } else {
        return Err(invalid(
            "the part of the batch already received ends inside a character",
        ));
    };
    let end = before.offset.max(body.offset.saturating_add(len));

    let mut file_bytes = before.file_bytes;
    if !fresh.is_empty() {
        // A writer that does not match what the store recorded (a refused
        // record, a restart) is made again, which cuts off what was never
        // recorded.
        let stale = open
            .as_ref()
            .is_none_or(|o| i64::try_from(o.len).ok() != Some(before.file_bytes));
        let text = fresh.to_string();
        let stream = body.stream;
        let adapter = before.adapter;
        let taken = if stale { None } else { open.take() };
        let path = of.path(store);
        let cap = outputs.cap;
        let elapsed = Duration::from_millis(
            before
                .started
                .map_or(0, |started| now_millis().saturating_sub(started).max(0))
                .unsigned_abs(),
        );
        let keep = u64::try_from(before.file_bytes).unwrap_or(0);
        let written = tokio::task::spawn_blocking(move || -> std::io::Result<Open> {
            let mut open = match taken {
                Some(open) => open,
                None => Open {
                    writer: TranscriptWriter::resume(&path, cap, Scrubber::new(), keep, elapsed)?,
                    len: keep,
                    feed: Feed::new(adapter),
                },
            };
            let bytes = text.as_bytes();
            match stream {
                StreamCode::Out => {
                    open.feed.push(bytes);
                    open.writer.push(Stream::Out, bytes);
                }
                StreamCode::Err => open.writer.push(Stream::Err, bytes),
            }
            open.len = open.writer.sync()?;
            Ok(open)
        })
        .await
        .map_err(io_failed)?;
        match written {
            Ok(written) => {
                file_bytes = i64::try_from(written.len).unwrap_or(i64::MAX);
                *open = Some(written);
            }
            Err(err) => {
                *open = None;
                return Err(io_failed(err));
            }
        }
    }
    Ok(Ok(Placed {
        end,
        file_bytes,
        accepted: fresh_len(skip, body.data.len()),
    }))
}

/// The cost the program reported in what was streamed so far.
pub(crate) fn cost_of(open: Option<&Open>) -> Option<i64> {
    open.and_then(|o| o.feed.cost())
}

pub(crate) fn check_batch(body: &OutputBody) -> ApiResult<()> {
    if body.offset < 0 {
        return Err(invalid("offset is never negative"));
    }
    if body.data.len() > MAX_BATCH_BYTES {
        return Err(invalid("a batch carries at most 1 MiB of text"));
    }
    Ok(())
}

/// What the first transaction found.
enum Checked {
    Replay(Replayed),
    Holds {
        at: remote_runs::OutputAt,
        /// The adapter of the agent's tool, the same a local run uses.
        adapter: Option<&'static Adapter>,
        max_cost: Option<i64>,
    },
}

/// `POST /worker/runs/{id}/output`; see the module docs.
pub(crate) async fn output(
    State(store): State<Store>,
    Extension(access): Extension<Access>,
    Extension(outputs): Extension<Outputs>,
    Path(run_id): Path<i64>,
    ApiJson(body): ApiJson<OutputBody>,
) -> ApiResult<Response> {
    let Access::Worker(worker_id) = access else {
        return Err(StoreError::from(Rejection::Forbidden(
            "only a worker key can call the worker routes".into(),
        ))
        .into());
    };
    check_batch(&body)?;
    let key = idem::request_key();
    let slot = outputs.slot(Of::Run(run_id));
    let mut open = slot.lock().await;

    let lease = body.lease_id.clone();
    let retention = store.request_retention();
    let checked = store
        .write(move |tx| {
            let now = now_millis();
            if let Some(key) = &key
                && let Some(replayed) = request_log::claim(tx, key, now, retention)?
            {
                return Ok(Checked::Replay(replayed));
            }
            let at = remote_runs::output_at(tx, now, worker_id, run_id, &lease)?;
            let agent = agents::agent_config(tx, at.agent_id)?;
            Ok(Checked::Holds {
                at,
                adapter: adapter::for_agent(
                    agent.tool.as_deref(),
                    agent.private.as_ref().map_or("", |p| p.command.as_str()),
                ),
                max_cost: agent.max_cost_micros,
            })
        })
        .await;
    let (at, adapter, max_cost) = match checked {
        Ok(Checked::Replay(replayed)) => {
            return Ok(no_store(idem::respond(Run::Replayed(replayed))));
        }
        Ok(Checked::Holds {
            at,
            adapter,
            max_cost,
        }) => (at, adapter, max_cost),
        Err(err) => {
            if matches!(err, StoreError::Rejected(Rejection::Conflict(_))) {
                *open = None;
                outputs.forget(Of::Run(run_id));
            }
            return Err(err.into());
        }
    };

    let before = Before {
        offset: at.offset,
        file_bytes: at.file_bytes,
        started: at.started,
        adapter,
    };
    let Placed {
        end,
        file_bytes,
        accepted,
    } = match place(&store, &outputs, Of::Run(run_id), &mut open, before, &body).await? {
        Ok(placed) => placed,
        Err(answer) => return Ok(answer),
    };
    let cost = cost_of(open.as_ref());
    let session = open.as_ref().and_then(|o| o.feed.session());
    let cap = i64::try_from(outputs.cap).unwrap_or(i64::MAX);
    let lease = body.lease_id.clone();
    let answer = idem::json(&store, StatusCode::OK, move |tx| {
        let now = now_millis();
        remote_runs::record_output(tx, now, worker_id, run_id, &lease, end, file_bytes)?;
        // Saved as soon as it is reported, as a local run's is.
        if let Some(session) = &session
            && let Some(context) = runs::get_run(tx, run_id)?.run.context_id
            && let Err(err) = contexts::record_use(tx, now, context, run_id, Some(session))
        {
            tracing::warn!(run = run_id, context, error = %err, "could not save the context's session");
        }
        let stop = match (cost, max_cost) {
            (Some(cost), Some(max)) if cost > max => Some(ServerStop {
                limit: StopLimit::Cost,
                max,
                observed: cost,
            }),
            _ if end > cap => Some(ServerStop {
                limit: StopLimit::Transcript,
                max: cap,
                observed: end,
            }),
            _ => None,
        };
        if let Some(stop) = stop {
            remote_runs::request_stop(tx, now, run_id, stop)?;
        }
        let cancel_requested = runs::get_run(tx, run_id)?.run.cancel_requested.is_some();
        Ok(json!({
            "offset": end,
            "accepted": i64::try_from(accepted).unwrap_or(0),
            "cancel_requested": cancel_requested,
        }))
    })
    .await;
    if answer.is_err() {
        // The file may hold a batch the store did not record; the next
        // batch makes the writer again and cuts it off.
        *open = None;
    }
    answer.map(no_store)
}

fn fresh_len(skip: usize, len: usize) -> usize {
    len.saturating_sub(skip)
}

/// A batch that starts past what the server has: `409` with the offset to
/// resend from.
fn gap(expected: i64) -> Response {
    no_store(
        (
            StatusCode::CONFLICT,
            Json(json!({
                "error": format!("a gap in the output: send from offset {expected}"),
                "expected_offset": expected,
            })),
        )
            .into_response(),
    )
}

fn invalid(reason: &str) -> ApiError {
    StoreError::from(Rejection::Invalid(reason.into())).into()
}
