//! Starts and judges the check of a finished top card. The rules are
//! `aurora_store::parents`.

use std::time::Duration;

use aurora_store::parents::{self, CheckStarter};
use aurora_store::runs::{Created, RunReason};
use aurora_store::rusqlite::Transaction;
use aurora_store::{Store, StoreError, now_millis};

use crate::Runner;
use crate::runner::StartRequest;

const IDLE: Duration = Duration::from_millis(500);

impl CheckStarter for Runner {
    fn start_check(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        agent_id: i64,
        project: &str,
        number: i64,
        message: String,
    ) -> Result<Created, StoreError> {
        self.check_in_tx(
            tx,
            now,
            &StartRequest {
                agent_id,
                project: project.to_string(),
                number,
                reason: RunReason::Manual,
                trigger_event_id: None,
                comment_id: None,
                actor: None,
                message: Some(message),
                base_branch: None,
                context_id: None,
                context_name: None,
                fresh: false,
            },
        )
    }
}

/// Runs until the store closes; the coordinator's task holds it.
pub(crate) async fn run(store: Store, runner: Runner) {
    let mut failing = false;
    loop {
        let step = match store.read(parents::pending).await {
            Ok(true) => {
                let starter = runner.clone();
                store
                    .write_background(move |tx| parents::step(tx, now_millis(), &starter))
                    .await
            }
            Ok(false) => Ok(Vec::new()),
            Err(err) => Err(err),
        };
        match step {
            Ok(started) => {
                failing = false;
                crate::coordinator::launch(&runner, started);
            }
            Err(StoreError::Closed) => return,
            Err(err) => {
                if !failing {
                    tracing::warn!(error = %err, "a whole card could not be checked; retrying");
                }
                failing = true;
            }
        }
        tokio::time::sleep(IDLE).await;
    }
}
