//! #334: `tga collect` stopped by SIGTERM or SIGINT.
//!
//! Why: the weekly runs collect under `timeout <duration>`, which sends
//! SIGTERM and never follows with SIGKILL. The interrupted phases must still
//! log their end, and the process must always exit, or the weekly hangs.
//! What: each test runs the real binary against a local listener that accepts
//! connections and never answers, then signals it.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Longest wait for the process to reach the state a test signals it in.
const READY: Duration = Duration::from_secs(60);

/// Longest accepted time from signal to exit. tga's own bound is 3 s; the
/// stuck call would hold for 30 s or more.
const EXIT_LIMIT: Duration = Duration::from_secs(10);

const POLL: Duration = Duration::from_millis(20);

/// Kills the child if the test fails before it exits.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A server that accepts every connection, counts it, and never answers.
fn silent_server() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    std::thread::spawn(move || {
        let mut held = Vec::new();
        while let Ok((sock, _)) = listener.accept() {
            held.push(sock);
            counter.fetch_add(1, Ordering::SeqCst);
        }
    });
    (addr, accepted)
}

fn poll_until(what: &str, mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < READY, "timed out waiting for {what}");
        std::thread::sleep(POLL);
    }
}

/// Start `tga --log info collect` over `config`, away from any real proxy.
fn spawn_collect(dir: &Path, config: &str, https_proxy: Option<SocketAddr>, log: Stdio) -> Running {
    let config_path = dir.join("config.yaml");
    std::fs::write(&config_path, config).expect("write config");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tga"));
    cmd.arg("--config")
        .arg(&config_path)
        .arg("--database")
        .arg(dir.join("tga.db"))
        .args(["--log", "info", "collect", "--no-validate"])
        .env("TRUSTY_NO_UPDATE_CHECK", "1")
        .env("NO_COLOR", "1")
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    for var in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"] {
        cmd.env_remove(var).env_remove(var.to_lowercase());
    }
    if let Some(addr) = https_proxy {
        // The API base is fixed, so the silent server stands in as the proxy:
        // every request stops at 127.0.0.1.
        cmd.env("HTTPS_PROXY", format!("http://{addr}"));
    }
    Running(cmd.spawn().expect("spawn tga"))
}

/// A config whose only work is the PR listing of one made-up repository.
const PR_CONFIG: &str = "repositories: []\ngithub:\n  token: placeholder\n  \
                         repo: acme/widgets\n  fetch_prs: true\n";

fn send(child: &Running, signal: &str) {
    let status = Command::new("kill")
        .args([signal, &child.0.id().to_string()])
        .status()
        .expect("run kill");
    assert!(status.success(), "kill {signal} failed");
}

/// Wait for the exit that must follow a signal sent just now.
fn exit_after_signal(child: &mut Running) -> ExitStatus {
    let sent = Instant::now();
    loop {
        if let Some(status) = child.0.try_wait().expect("try_wait") {
            return status;
        }
        assert!(
            sent.elapsed() < EXIT_LIMIT,
            "tga still running {EXIT_LIMIT:?} after the signal"
        );
        std::thread::sleep(POLL);
    }
}

fn matching<'a>(log: &'a str, needles: &[&str]) -> Vec<&'a str> {
    log.lines()
        .filter(|l| needles.iter().all(|n| l.contains(n)))
        .collect()
}

/// Why: #334 — "each phase end is logged, including when it is cut short"
/// must hold for the signal `timeout` sends, and for a phase on a spawned task.
/// What: signals a collect stuck in the PR listing and asserts, for the outer
/// phase and the spawned one, one start line and one `cut_short` end line with
/// elapsed time; a non-zero exit within the bound; and an unfinished run row.
/// SIGTERM is also sent twice in a row, because GNU `timeout` signals the
/// child and then the child's process group.
/// Test: this test itself.
#[test]
fn a_signalled_collect_logs_every_open_phase_as_cut_short_and_exits() {
    for signals in [&["-TERM"][..], &["-TERM", "-TERM"], &["-INT"]] {
        let (addr, accepted) = silent_server();
        let dir = tempfile::tempdir().expect("tempdir");
        let log_path: PathBuf = dir.path().join("collect.log");
        let log_file = std::fs::File::create(&log_path).expect("log file");
        let mut child = spawn_collect(dir.path(), PR_CONFIG, Some(addr), log_file.into());
        let log = || std::fs::read_to_string(&log_path).expect("read log");
        poll_until("the PR listing request", || {
            accepted.load(Ordering::SeqCst) > 0
                && log().contains("collect phase started phase=\"github-pr-list\"")
        });

        for signal in signals {
            // The second copy may find the process already gone.
            if child.0.try_wait().expect("try_wait").is_none() {
                send(&child, signal);
            }
        }
        let status = exit_after_signal(&mut child);

        let log = log();
        assert!(!status.success(), "{signals:?}: {status}\n{log}");
        for phase in ["phase=\"pr-fetch\"", "phase=\"github-pr-list\""] {
            assert_eq!(
                matching(&log, &["collect phase started", phase]).len(),
                1,
                "{signals:?}: start of {phase}\n{log}"
            );
            assert_eq!(
                matching(&log, &["collect phase ended", phase]).len(),
                1,
                "{signals:?}: end of {phase}\n{log}"
            );
            assert_eq!(
                matching(
                    &log,
                    &[
                        "collect phase ended",
                        phase,
                        "outcome=\"cut_short\"",
                        "elapsed_s="
                    ]
                )
                .len(),
                1,
                "{signals:?}: cut_short end of {phase}\n{log}"
            );
        }
        // As after a hard kill: the run row exists and is not finished.
        let db = rusqlite::Connection::open(dir.path().join("tga.db")).expect("open db");
        let (rows, finished): (i64, i64) = db
            .query_row(
                "SELECT COUNT(*), COUNT(finished_at) FROM collect_run_reviewer_faults",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("run row");
        assert_eq!((rows, finished), (1, 0), "{signals:?}");
    }
}

/// Why: #334 — `timeout` sends no SIGKILL, so a call that ignores cancellation
/// must not keep the process alive.
/// What: signals a collect whose thread is blocked inside a libgit2 fetch from
/// the silent server; it must exit non-zero within the bound.
/// Test: this test itself.
#[test]
fn a_signalled_collect_exits_while_a_blocking_fetch_ignores_cancellation() {
    let (addr, accepted) = silent_server();
    let dir = tempfile::tempdir().expect("tempdir");
    let repo_path = dir.path().join("widgets");
    let repo = git2::Repository::init(&repo_path).expect("init");
    repo.remote("origin", &format!("http://{addr}/acme/widgets.git"))
        .expect("remote");
    let config = format!(
        "repositories:\n  - name: widgets\n    path: {}\n",
        repo_path.display()
    );
    let mut child = spawn_collect(dir.path(), &config, None, Stdio::null());
    poll_until("the fetch to connect", || {
        accepted.load(Ordering::SeqCst) > 0
    });

    send(&child, "-TERM");
    let status = exit_after_signal(&mut child);
    assert!(!status.success(), "{status}");
}

/// Why: #334 — the exit bound matters more than the log line, so a log reader
/// that stopped reading must not hold the process.
/// What: fills the child's stderr socket so any further log write blocks, then
/// sends SIGTERM; it must exit non-zero within the bound.
/// Test: this test itself.
#[test]
fn a_signalled_collect_exits_while_its_log_stream_is_blocked() {
    let (addr, _accepted) = silent_server();
    let dir = tempfile::tempdir().expect("tempdir");
    let (mut reader, mut writer) = UnixStream::pair().expect("socketpair");
    let log = Stdio::from(OwnedFd::from(writer.try_clone().expect("clone")));
    let mut child = spawn_collect(dir.path(), PR_CONFIG, Some(addr), log);

    reader.set_read_timeout(Some(READY)).expect("read timeout");
    let mut seen = Vec::new();
    let mut buf = [0u8; 4096];
    while !String::from_utf8_lossy(&seen).contains("phase=\"github-pr-list\"") {
        let n = reader.read(&mut buf).expect("read the child's log");
        assert!(n > 0, "the log ended early");
        seen.extend_from_slice(&buf[..n]);
    }
    // Fill the buffer to the last byte, then make writes block again.
    writer.set_nonblocking(true).expect("nonblocking");
    for chunk in [4096, 1] {
        while writer.write(&buf[..chunk]).is_ok() {}
    }
    writer.set_nonblocking(false).expect("blocking");

    send(&child, "-TERM");
    let status = exit_after_signal(&mut child);
    assert!(!status.success(), "{status}");
}
