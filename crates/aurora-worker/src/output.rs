//! A run's output on its way to the server.
//!
//! The agent's bytes become text ([`Decoder`]: whole UTF-8 characters, an
//! invalid sequence becomes U+FFFD), lose the run's key ([`Scrub`]) and are
//! appended to the run's local copy `runs/<id>/output.log` ([`Spool`]). The
//! sender reads them back from that file by offset, so the server's offsets
//! (UTF-8 bytes, one count for both streams) are the file's, unsent output
//! takes no memory however long the server is away, and nothing is dropped.
//! The file is not synced: if the worker dies, its run ends `interrupted`
//! on the server and is never resent.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Standard output or standard error, as the server names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Out,
    Err,
}

impl Stream {
    pub fn code(self) -> &'static str {
        match self {
            Stream::Out => "o",
            Stream::Err => "e",
        }
    }
}

/// Bytes to text, a chunk at a time: a character split between two chunks
/// is kept until its end arrives.
#[derive(Default)]
pub struct Decoder {
    pending: Vec<u8>,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        let mut at = 0;
        loop {
            match std::str::from_utf8(&self.pending[at..]) {
                Ok(text) => {
                    out.push_str(text);
                    at = self.pending.len();
                    break;
                }
                Err(err) => {
                    let valid = at + err.valid_up_to();
                    out.push_str(&String::from_utf8_lossy(&self.pending[at..valid]));
                    match err.error_len() {
                        Some(bad) => {
                            out.push('\u{fffd}');
                            at = valid + bad;
                        }
                        // An unfinished character at the end: wait for more.
                        None => {
                            at = valid;
                            break;
                        }
                    }
                }
            }
        }
        self.pending.drain(..at);
        out
    }

    /// The end of the stream: an unfinished character becomes U+FFFD.
    pub fn finish(&mut self) -> String {
        let rest = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        rest
    }
}

pub const REDACTED: &str = "[redacted]";

/// Replaces a secret in a stream of text. A tail that could be the start of
/// the secret is held back until the next chunk, so a secret split between
/// two chunks is still found; any other text passes at once, so an agent
/// that goes quiet does not have its last line held.
pub struct Scrub {
    secret: String,
    pending: String,
}

impl Scrub {
    pub fn new(secret: &str) -> Scrub {
        Scrub {
            secret: secret.to_string(),
            pending: String::new(),
        }
    }

    pub fn push(&mut self, text: &str) -> String {
        self.pending.push_str(text);
        if self.secret.is_empty() {
            return std::mem::take(&mut self.pending);
        }
        self.pending = self.pending.replace(&self.secret, REDACTED);
        let longest = self.pending.len().min(self.secret.len() - 1);
        let keep = (1..=longest)
            .rev()
            .map(|len| self.pending.len() - len)
            .find(|&at| {
                self.pending.is_char_boundary(at) && self.secret.starts_with(&self.pending[at..])
            })
            .unwrap_or(self.pending.len());
        let rest = self.pending.split_off(keep);
        std::mem::replace(&mut self.pending, rest)
    }

    pub fn finish(&mut self) -> String {
        std::mem::take(&mut self.pending)
    }
}

/// One stream's way into the spool.
pub struct Feed {
    pub stream: Stream,
    decoder: Decoder,
    scrub: Scrub,
}

impl Feed {
    pub fn new(stream: Stream, secret: &str) -> Feed {
        Feed {
            stream,
            decoder: Decoder::default(),
            scrub: Scrub::new(secret),
        }
    }

    pub fn push(&mut self, bytes: &[u8]) -> String {
        let text = self.decoder.push(bytes);
        self.scrub.push(&text)
    }

    pub fn finish(&mut self) -> String {
        let text = self.decoder.finish();
        let mut out = self.scrub.push(&text);
        out.push_str(&self.scrub.finish());
        out
    }
}

/// A batch to send: `text` starts at byte `offset` of the run's output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    pub offset: u64,
    pub stream: Stream,
    pub text: String,
}

/// The run's output file and what of it the server has.
pub struct Spool {
    path: PathBuf,
    file: File,
    /// Where each stream's stretch starts: the stream changes at each entry.
    segments: Vec<(u64, Stream)>,
    written: u64,
    sent: u64,
}

impl Spool {
    pub fn create(path: &Path) -> std::io::Result<Spool> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .read(true)
            .open(path)?;
        Ok(Spool {
            path: path.to_path_buf(),
            file,
            segments: Vec::new(),
            written: 0,
            sent: 0,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn append(&mut self, stream: Stream, text: &str) -> std::io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.file.seek(SeekFrom::Start(self.written))?;
        self.file.write_all(text.as_bytes())?;
        if self.segments.last().is_none_or(|(_, last)| *last != stream) {
            self.segments.push((self.written, stream));
        }
        self.written += text.len() as u64;
        Ok(())
    }

    /// Whether `text` is in the output from `offset` on (its last 64 KiB).
    pub fn says_since(&mut self, offset: u64, text: &str) -> bool {
        let from = offset.max(self.written.saturating_sub(64 * 1024));
        let mut bytes = Vec::new();
        let read = self.file.seek(SeekFrom::Start(from)).and_then(|_| {
            (&mut self.file)
                .take(self.written - from)
                .read_to_end(&mut bytes)
        });
        read.is_ok() && String::from_utf8_lossy(&bytes).contains(text)
    }

    pub fn written(&self) -> u64 {
        self.written
    }

    pub fn sent(&self) -> u64 {
        self.sent
    }

    /// The server has everything before `offset`.
    pub fn acknowledge(&mut self, offset: u64) {
        self.sent = self.sent.max(offset.min(self.written));
    }

    /// The server asks to send again from `offset` (it lost a batch).
    pub fn resend_from(&mut self, offset: u64) {
        self.sent = offset.min(self.written);
    }

    /// The next batch, at most `max` bytes and of one stream; `None` when
    /// everything was sent.
    pub fn next_batch(&mut self, max: usize) -> std::io::Result<Option<Batch>> {
        if self.sent >= self.written {
            return Ok(None);
        }
        let at = self
            .segments
            .partition_point(|(start, _)| *start <= self.sent)
            .saturating_sub(1);
        let (_, stream) = self.segments[at];
        let end = self
            .segments
            .get(at + 1)
            .map_or(self.written, |(start, _)| *start);
        let len = usize::try_from(end - self.sent)
            .unwrap_or(usize::MAX)
            .min(max);
        let mut bytes = vec![0_u8; len];
        self.file.seek(SeekFrom::Start(self.sent))?;
        self.file.read_exact(&mut bytes)?;
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            // Cut at `max` inside a character: send up to it.
            Err(err) => {
                let valid = err.utf8_error().valid_up_to();
                let mut bytes = err.into_bytes();
                bytes.truncate(valid);
                String::from_utf8(bytes).map_err(std::io::Error::other)?
            }
        };
        if text.is_empty() {
            return Err(std::io::Error::other("a batch smaller than one character"));
        }
        Ok(Some(Batch {
            offset: self.sent,
            stream,
            text,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_split_character_waits_for_its_end() {
        let mut d = Decoder::default();
        let e = "\u{e9}".as_bytes();
        assert_eq!(d.push(&[b'a', e[0]]), "a");
        assert_eq!(d.push(&[e[1], b'b']), "\u{e9}b");
        assert_eq!(d.push(&[0xff, b'c']), "\u{fffd}c");
        assert_eq!(d.push(&[e[0]]), "");
        assert_eq!(d.finish(), "\u{fffd}");
    }

    #[test]
    fn a_secret_split_between_chunks_is_still_hidden() {
        let mut s = Scrub::new("aur_secret");
        let mut out = s.push("key aur_se");
        out.push_str(&s.push("cret and aur_secret\u{e9}"));
        out.push_str(&s.finish());
        assert_eq!(out, "key [redacted] and [redacted]\u{e9}");
        let mut s = Scrub::new("k");
        assert_eq!(s.push("a k b"), "a [redacted] b");
        // Text that cannot start the secret is not held back.
        let mut s = Scrub::new("aur_secret");
        assert_eq!(s.push("LINE 0\n"), "LINE 0\n");
        assert_eq!(s.push("x au"), "x ");
        assert_eq!(s.push("rora!"), "aurora!");
    }

    #[test]
    fn batches_follow_the_streams_and_the_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let mut spool = Spool::create(&dir.path().join("output.log")).unwrap();
        assert_eq!(spool.next_batch(10).unwrap(), None);
        spool.append(Stream::Out, "hello ").unwrap();
        spool.append(Stream::Out, "world").unwrap();
        spool.append(Stream::Err, "\u{e9}rr").unwrap();
        let first = spool.next_batch(100).unwrap().unwrap();
        assert_eq!(
            first,
            Batch {
                offset: 0,
                stream: Stream::Out,
                text: "hello world".into()
            }
        );
        spool.acknowledge(11);
        // The cut falls inside the two-byte character: nothing is split.
        assert!(spool.next_batch(1).is_err());
        let second = spool.next_batch(3).unwrap().unwrap();
        assert_eq!(second.text, "\u{e9}r");
        assert_eq!(second.stream, Stream::Err);
        spool.acknowledge(14);
        let third = spool.next_batch(100).unwrap().unwrap();
        assert_eq!((third.offset, third.text.as_str()), (14, "r"));
        spool.acknowledge(15);
        assert_eq!(spool.next_batch(100).unwrap(), None);
        spool.resend_from(6);
        let again = spool.next_batch(100).unwrap().unwrap();
        assert_eq!((again.offset, again.text.as_str()), (6, "world"));
        assert_eq!(
            std::fs::read_to_string(spool.path()).unwrap(),
            "hello world\u{e9}rr"
        );
    }
}
