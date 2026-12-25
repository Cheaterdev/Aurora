//! The bounded capture of a process's output: only the last bytes are kept in
//! the tail (it goes on the run row), every byte is also handed to the caller
//! (the transcript, usage reading), and the pipes are always drained so a
//! chatty child never blocks.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// The longest [`drain`] waits for readers that are still reading.
const DRAIN_MOST: Duration = Duration::from_secs(30);
/// The checks without progress that make up one quiet time, so that one late
/// wake-up of a busy runtime does not count as all of it.
const QUIET_CHECKS: u32 = 4;

/// Waits for the pipe readers of a process that has ended. What it printed may
/// still be in the pipes, and on a busy machine reading it can take longer than
/// any fixed wait, so a reader is cut off only when `progress` stood still for
/// `quiet` (something else holds the pipe open), or after [`DRAIN_MOST`].
pub async fn drain(readers: Vec<JoinHandle<()>>, progress: impl Fn() -> u64, quiet: Duration) {
    let started = Instant::now();
    for mut reader in readers {
        let mut seen = progress();
        let mut silent = 0;
        while tokio::time::timeout(quiet / QUIET_CHECKS, &mut reader)
            .await
            .is_err()
        {
            let now = progress();
            silent = if now == seen { silent + 1 } else { 0 };
            seen = now;
            if silent >= QUIET_CHECKS || started.elapsed() >= DRAIN_MOST {
                reader.abort();
                break;
            }
        }
    }
}

/// The last `cap` bytes written, however much was.
pub struct Tail {
    buf: Vec<u8>,
    cap: usize,
    dropped: bool,
    seen: u64,
}

impl Tail {
    pub fn new(cap: usize) -> Tail {
        Tail {
            buf: Vec::new(),
            cap,
            dropped: false,
            seen: 0,
        }
    }

    /// How many bytes were pushed in all.
    pub fn seen(&self) -> u64 {
        self.seen
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.seen += bytes.len() as u64;
        self.buf.extend_from_slice(bytes);
        // Trimmed in steps so a long stream is not shifted on every read.
        if self.buf.len() > self.cap * 2 {
            self.trim();
        }
    }

    fn trim(&mut self) {
        if self.buf.len() > self.cap {
            let cut = self.buf.len() - self.cap;
            self.buf.drain(..cut);
            self.dropped = true;
        }
    }

    /// The kept text (lossy UTF-8) and whether older output was dropped.
    pub fn finish(&mut self) -> (String, bool) {
        self.trim();
        let mut start = 0;
        if self.dropped {
            // The cut may have split a character: skip its continuation bytes.
            while self.buf.get(start).is_some_and(|b| b & 0xC0 == 0x80) {
                start += 1;
            }
        }
        (
            String::from_utf8_lossy(&self.buf[start..]).into_owned(),
            self.dropped,
        )
    }
}

pub type SharedTail = Arc<Mutex<Tail>>;

/// Reads `reader` to its end into the tail, handing every chunk to `also`
/// as well. Never stops early on a full tail or whatever `also` does.
pub async fn pump<R: AsyncRead + Unpin>(
    mut reader: R,
    tail: SharedTail,
    mut also: impl FnMut(&[u8]),
) {
    let mut chunk = vec![0_u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                tail.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(&chunk[..n]);
                also(&chunk[..n]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reader of a pipe that gets `chunks` chunks, 40 ms apart, and then
    /// either ends or is held open; and the tail it fills.
    fn reading(chunks: u32, held_open: bool) -> (JoinHandle<()>, SharedTail) {
        use tokio::io::AsyncWriteExt;
        let (mut write, read) = tokio::io::duplex(64);
        tokio::spawn(async move {
            for _ in 0..chunks {
                let _ = write.write_all(b"line\n").await;
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            let _ = write.write_all(b"END").await;
            if held_open {
                std::future::pending::<()>().await;
            }
        });
        let tail: SharedTail = Arc::new(Mutex::new(Tail::new(1024)));
        (tokio::spawn(pump(read, tail.clone(), |_| {})), tail)
    }

    async fn drained(chunks: u32, held_open: bool) -> String {
        let (reader, tail) = reading(chunks, held_open);
        let progress = || tail.lock().unwrap().seen();
        drain(vec![reader], progress, Duration::from_millis(400)).await;
        tail.lock().unwrap().finish().0
    }

    #[tokio::test(start_paused = true)]
    async fn a_reader_still_reading_is_waited_for_past_the_quiet_time() {
        assert!(drained(50, false).await.ends_with("END"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_pipe_held_open_is_given_up_on_once_quiet() {
        let started = Instant::now();
        assert!(drained(1, true).await.ends_with("END"));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn keeps_the_last_bytes_and_says_so() {
        let mut tail = Tail::new(10);
        for _ in 0..100 {
            tail.push(b"0123456789");
        }
        tail.push(b"END");
        let (text, dropped) = tail.finish();
        assert!(dropped);
        assert_eq!(text.len(), 10);
        assert!(text.ends_with("END"));
    }

    #[test]
    fn short_output_is_kept_whole() {
        let mut tail = Tail::new(10);
        tail.push(b"abc");
        assert_eq!(tail.finish(), ("abc".to_string(), false));
    }

    #[test]
    fn a_cut_inside_a_character_does_not_start_with_garbage() {
        let mut tail = Tail::new(5);
        tail.push("\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}x".as_bytes());
        let (text, dropped) = tail.finish();
        assert!(dropped);
        assert!(!text.contains('\u{fffd}'), "{text:?}");
    }
}
