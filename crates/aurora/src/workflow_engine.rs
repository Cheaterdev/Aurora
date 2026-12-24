//! The background task of the agent workflow engine. What a link does lives in
//! `aurora_store::workflow_engine`; this keeps it going and launches the runs.

use std::time::Duration;

use aurora_store::runs::RunStatus;
use aurora_store::workflow_engine::Settings;
use aurora_store::{Store, StoreError, now_millis, workflow_engine, workflows};
use tokio::task::JoinHandle;

use crate::Runner;

/// Turns agent steps on: the links of workflow nodes. Off unless set to `1`:
/// node rights, limits and confirmation are enforced, but link caps are not,
/// and not every loop can be traced (see `docs/workflows.md`). Action blocks
/// run either way.
pub const ENV: &str = "AURORA_WORKFLOW_ENGINE";

/// How long the engine sleeps when there is nothing to do.
const IDLE: Duration = Duration::from_millis(250);

/// Starts the engine. It writes events, so the caller aborts it before the
/// store closes; an aborted pass loses nothing (one step, one transaction).
pub async fn spawn(
    store: Store,
    runner: Runner,
    settings: Settings,
) -> Result<JoinHandle<()>, StoreError> {
    store
        .write_background(move |tx| {
            workflow_engine::register_consumer(tx, now_millis())?;
            workflows::finish_block_upgrade(tx, now_millis(), settings.agent_steps)
        })
        .await?;
    Ok(tokio::spawn(async move {
        let mut failing = false;
        loop {
            let starter = runner.clone();
            let step = store
                .write_background(move |tx| {
                    workflow_engine::step_with(tx, now_millis(), settings, &starter)
                })
                .await;
            match step {
                Ok(step) => {
                    failing = false;
                    for created in step.started {
                        if created.run.status == RunStatus::Queued {
                            runner.wake();
                        }
                        runner.launch(created);
                    }
                    if step.more {
                        continue;
                    }
                }
                Err(StoreError::Closed) => return,
                Err(err) => {
                    if !failing {
                        tracing::warn!(error = %err, "the workflow engine could not go on; retrying");
                    }
                    failing = true;
                }
            }
            tokio::time::sleep(IDLE).await;
        }
    }))
}
