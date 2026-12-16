//! The background task that asks the gates again after events that may lift a
//! block. What is asked lives in `aurora_store::gate_recheck`; this keeps it
//! going.

use std::time::Duration;

use aurora_store::{Store, StoreError, gate_recheck, now_millis};
use tokio::task::JoinHandle;

/// How long the task sleeps when it has caught up with the log.
const IDLE: Duration = Duration::from_millis(500);

/// Starts the re-check. It writes events, so the caller aborts it before the
/// store closes; an aborted pass loses nothing (one batch, one transaction).
pub async fn spawn(store: Store) -> Result<JoinHandle<()>, StoreError> {
    store
        .write_background(|tx| gate_recheck::register_consumer(tx, now_millis()))
        .await?;
    Ok(tokio::spawn(async move {
        let mut failing = false;
        loop {
            match store
                .write_background(|tx| gate_recheck::step(tx, now_millis()))
                .await
            {
                Ok(more) => {
                    failing = false;
                    if more {
                        continue;
                    }
                }
                Err(StoreError::Closed) => return,
                Err(err) => {
                    if !failing {
                        tracing::warn!(error = %err, "the gate re-check could not go on; retrying");
                    }
                    failing = true;
                }
            }
            tokio::time::sleep(IDLE).await;
        }
    }))
}
