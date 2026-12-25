//! Whether a commit is flushed to disk before it is acknowledged.
//!
//! The product always flushes (`synchronous=FULL`). Only a build for tests
//! (`cfg(test)` or the `failpoints` feature) can skip it, because thousands of
//! tests flushing to one disk spend most of their time waiting for each other.
//! Such a build still flushes in every process a crash test can kill: the
//! server binary calls [`keep_flushing`], and a test process started with a
//! failpoint armed flushes too. `AURORA_TEST_FLUSH=1` makes any run flush.

#[cfg(any(test, feature = "failpoints"))]
static KEEP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Makes this process flush every commit, whatever it was built with. Every
/// program that serves a database calls this before opening it.
pub fn keep_flushing() {
    #[cfg(any(test, feature = "failpoints"))]
    KEEP.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// The value of `PRAGMA synchronous` for a connection.
pub(crate) fn synchronous() -> &'static str {
    #[cfg(any(test, feature = "failpoints"))]
    if !KEEP.load(std::sync::atomic::Ordering::SeqCst)
        && std::env::var_os("AURORA_TEST_FAILPOINT").is_none()
        && std::env::var_os("AURORA_TEST_FLUSH").is_none()
    {
        return "OFF";
    }
    "FULL"
}
