//! Output capture for runs: the bounded tail comes from
//! [`aurora_exec::capture`]; the transcript and usage reading are added here.

use std::sync::Arc;

use tokio::io::AsyncRead;

pub use aurora_exec::capture::{SharedTail, Tail, drain};

use super::usage::Feed;
use crate::transcript::{Stream, TranscriptWriter};

/// Where a pipe's output goes besides the tail.
pub struct Sink {
    pub writer: TranscriptWriter,
    pub stream: Stream,
}

/// Reads `reader` to its end into the tail and the transcript. Never stops
/// early on a full tail or a full transcript.
pub async fn pump<R: AsyncRead + Unpin>(
    reader: R,
    tail: SharedTail,
    sink: Option<Sink>,
    usage: Option<Arc<Feed>>,
) {
    aurora_exec::capture::pump(reader, tail, |bytes| {
        if let Some(usage) = &usage {
            usage.push(bytes);
        }
        if let Some(sink) = &sink {
            sink.writer.push(sink.stream, bytes);
        }
    })
    .await;
}
