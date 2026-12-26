//! Bounded exit on SIGTERM and SIGINT (#334).
//!
//! Why: a signal's default action ends the process without running `Drop`, so
//! an interrupted collect phase never logged its end. Catching the signal must
//! not cost the exit: the weekly job runs under `timeout` with no SIGKILL
//! follow-up, so a tga that caught SIGTERM and stayed alive would hang it.
//! What: [`install`] starts one OS thread that waits for the first signal. It
//! runs the caller's log step on a second thread, waits at most `EXIT_BOUND`
//! for it, then ends the process by that same signal. Neither thread needs the
//! tokio runtime, so a stuck task cannot delay the exit. Nothing is cancelled
//! or unwound: the process stops as a hard kill would stop it.
//! [`hold_if_interrupted`] and the commit hook on every opened database stop
//! the threads that still run in between from reporting success or committing.
//! SIGKILL cannot be caught. Off Unix nothing is installed.
//! Test: `tests/collect_interrupt.rs`, `tests`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

/// Set by the signal handler itself, before any thread is woken.
static INTERRUPTED: LazyLock<Arc<AtomicBool>> = LazyLock::new(Arc::default);

/// Block the calling thread for good once a signal has been received.
///
/// Why: the process ends within a fixed bound after the signal; a thread that
/// went on could return success from `main` first.
/// What: returns at once when no signal was received, else never returns. The
/// watcher thread of [`install`] ends the process.
pub fn hold_if_interrupted() {
    hold_while(&INTERRUPTED);
}

fn hold_while(interrupted: &AtomicBool) {
    while interrupted.load(Ordering::SeqCst) {
        std::thread::park();
    }
}

/// Make `conn` commit nothing once a signal has been received.
///
/// Why: a run row, watermark or reviews-checked marker must not advance
/// between the signal and the exit.
/// What: a commit hook that blocks instead of returning, so the transaction
/// is still open when the process ends and SQLite discards it, as after a
/// kill. Without a signal the hook lets every commit through.
/// Test: `tests::a_commit_after_the_signal_never_lands`.
pub(crate) fn hold_commits(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    hold_commits_while(conn, Arc::clone(&INTERRUPTED))
}

fn hold_commits_while(
    conn: &rusqlite::Connection,
    interrupted: Arc<AtomicBool>,
) -> rusqlite::Result<()> {
    conn.commit_hook(Some(move || {
        hold_while(&interrupted);
        false
    }))
}

/// Without Unix signals there is nothing to install.
///
/// # Errors
///
/// None on this platform.
#[cfg(not(unix))]
pub fn install(_on_signal: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub use unix::install;

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::raw::c_int;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use signal_hook::consts::{SIGINT, SIGTERM};
    use signal_hook::iterator::Signals;
    use signal_hook::{flag, low_level};

    use super::INTERRUPTED;

    const SIGNALS: [c_int; 2] = [SIGTERM, SIGINT];

    /// Longest time from the first signal to the exit.
    pub(super) const EXIT_BOUND: Duration = Duration::from_secs(3);

    /// The same bound once a second signal arrives. Not zero: GNU `timeout`
    /// signals its child and then the child's process group, so one timeout
    /// is two SIGTERMs in a row and must still log the open phases.
    pub(super) const SECOND_SIGNAL_BOUND: Duration = Duration::from_secs(1);

    /// How often the wait looks for a second signal.
    const POLL: Duration = Duration::from_millis(20);

    /// Catch SIGTERM and SIGINT: run `on_signal`, then always exit.
    ///
    /// Why/What: see the module doc. `on_signal` runs on its own thread and is
    /// abandoned at the bound, so it may block, for example on a full log pipe.
    /// The process ends by re-raising the signal, so a parent sees the same
    /// status as without a handler (143 or 130 in a shell).
    /// Test: `tests/collect_interrupt.rs`.
    ///
    /// # Errors
    ///
    /// The watcher thread or a handler could not be set up. Signals still end
    /// the process then, without running `on_signal`.
    pub fn install(on_signal: impl FnOnce() + Send + 'static) -> io::Result<()> {
        let (ready_tx, ready_rx) = mpsc::channel();
        // The thread exists before any handler does, so a failed spawn leaves
        // the default action in place.
        thread::Builder::new()
            .name("tga-interrupt".into())
            .spawn(move || match register() {
                Ok(mut signals) => {
                    let _ = ready_tx.send(Ok(()));
                    let signal = signals.forever().next().unwrap_or(SIGTERM);
                    exit_after(signal, &mut signals, on_signal);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            })?;
        ready_rx
            .recv()
            .unwrap_or_else(|_| Err(io::Error::other("the signal watcher thread stopped")))
    }

    /// Register every handler.
    ///
    /// Until all are in place, and for good if one fails, a signal ends the
    /// process at once instead of being caught with nobody to act on it.
    fn register() -> io::Result<Signals> {
        let incomplete = Arc::new(AtomicBool::new(true));
        for signal in SIGNALS {
            flag::register_conditional_shutdown(signal, 128 + signal, Arc::clone(&incomplete))?;
        }
        for signal in SIGNALS {
            flag::register(signal, Arc::clone(&INTERRUPTED))?;
        }
        let signals = Signals::new(SIGNALS)?;
        incomplete.store(false, Ordering::SeqCst);
        Ok(signals)
    }

    fn exit_after(signal: c_int, signals: &mut Signals, on_signal: impl FnOnce() + Send + 'static) {
        let (done_tx, done_rx) = mpsc::channel();
        // A failed spawn drops `done_tx`, which ends the wait at once.
        let _ = thread::Builder::new().spawn(move || {
            on_signal();
            let _ = done_tx.send(());
        });
        wait_bounded(&done_rx, || signals.pending().next().is_some());
        let _ = low_level::emulate_default_handler(signal);
        // Reached only if the default action did not end the process.
        low_level::exit(128 + signal);
    }

    /// Wait until `done` answers or disconnects, at most [`EXIT_BOUND`], or
    /// [`SECOND_SIGNAL_BOUND`] once `second_signal` has returned true.
    ///
    /// Test: `super::tests::a_log_step_that_never_ends_is_abandoned_at_the_bound`.
    pub(super) fn wait_bounded(done: &Receiver<()>, mut second_signal: impl FnMut() -> bool) {
        let start = Instant::now();
        let mut bound = EXIT_BOUND;
        while let Some(left) = bound.checked_sub(start.elapsed()) {
            if done.recv_timeout(left.min(POLL)) != Err(RecvTimeoutError::Timeout) {
                return;
            }
            if second_signal() {
                bound = SECOND_SIGNAL_BOUND;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    /// Why: #334 — an interrupted run must not advance any stored state.
    /// What: with the flag clear a commit lands; with it set, the insert never
    /// returns and a second connection never sees the row. The blocked thread
    /// is left behind on purpose, as it is in the real process.
    /// Test: this test itself.
    #[test]
    fn a_commit_after_the_signal_never_lands() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("held.db");
        let conn = rusqlite::Connection::open(&path).expect("open");
        conn.pragma_update(None, "journal_mode", "WAL")
            .expect("wal");
        let interrupted = Arc::new(AtomicBool::new(false));
        hold_commits_while(&conn, Arc::clone(&interrupted)).expect("hook");
        conn.execute_batch("CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (1);")
            .expect("commits pass without a signal");

        interrupted.store(true, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            tx.send("inserting").expect("send");
            let _ = conn.execute("INSERT INTO t VALUES (2)", []);
            let _ = tx.send("returned");
        });
        assert_eq!(rx.recv(), Ok("inserting"));
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(300)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "the insert must block in its commit"
        );
        let rows: i64 = rusqlite::Connection::open(&path)
            .expect("reopen")
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .expect("count");
        assert_eq!(rows, 1);
    }

    /// Why: #334 — the exit bound matters more than the log line.
    /// What: a log step that never answers is abandoned after `EXIT_BOUND`, a
    /// second signal shortens that to `SECOND_SIGNAL_BOUND` without dropping
    /// it to zero, and a finished step ends the wait early.
    /// Test: this test itself.
    #[cfg(unix)]
    #[test]
    fn a_log_step_that_never_ends_is_abandoned_at_the_bound() {
        use super::unix::{wait_bounded, EXIT_BOUND, SECOND_SIGNAL_BOUND};
        use std::time::Instant;

        let (tx, never) = mpsc::channel();
        let start = Instant::now();
        wait_bounded(&never, || false);
        assert!(start.elapsed() >= EXIT_BOUND);
        assert!(start.elapsed() < EXIT_BOUND * 3, "{:?}", start.elapsed());

        let start = Instant::now();
        wait_bounded(&never, || true);
        assert!(start.elapsed() >= SECOND_SIGNAL_BOUND);
        assert!(start.elapsed() < EXIT_BOUND, "{:?}", start.elapsed());

        tx.send(()).expect("send");
        let start = Instant::now();
        wait_bounded(&never, || false);
        assert!(start.elapsed() < EXIT_BOUND, "{:?}", start.elapsed());
    }
}
