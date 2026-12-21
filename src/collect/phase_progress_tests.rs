//! #334: [`PhaseProgress`] start, progress, heartbeat and end lines.
//!
//! Why: a silent post-walk phase hid the slow step of two weekly runs; these
//! tests pin each line the phase must write.

use std::time::Duration;

use super::phase_progress::{PhaseOutcome, PhaseProgress};

/// Count captured lines that contain every needle.
fn count(lines: &[&str], needles: &[&str]) -> usize {
    lines
        .iter()
        .filter(|l| needles.iter().all(|n| l.contains(n)))
        .count()
}

/// Why: #334 criterion 1 — a progress line every N items.
/// What: five items at `every = 2` give lines at 2 and 4 only, with the repo
/// in flight, done/total and elapsed time; start and end lines frame them.
/// Test: this test itself.
#[tokio::test]
#[tracing_test::traced_test]
async fn every_n_items_logs_a_progress_line() {
    let p = PhaseProgress::start("unit-phase", 5, 2);
    for i in 0..5 {
        p.begin(&format!("acme/r{i}"));
        p.item_done();
    }
    p.finish(PhaseOutcome::Complete);
    logs_assert(|lines: &[&str]| {
        let checks = [
            (
                count(
                    lines,
                    &["collect phase started", "phase=\"unit-phase\"", "total=5"],
                ),
                1,
            ),
            (
                count(lines, &["collect phase progress", "trigger=\"every_n\""]),
                2,
            ),
            (
                count(
                    lines,
                    &[
                        "collect phase progress",
                        "repo=acme/r1",
                        "done=2",
                        "total=5",
                        "elapsed_s=",
                    ],
                ),
                1,
            ),
            (
                count(lines, &["collect phase progress", "repo=acme/r3", "done=4"]),
                1,
            ),
            (
                count(
                    lines,
                    &[
                        "collect phase ended",
                        "outcome=\"complete\"",
                        "done=5",
                        "elapsed_s=",
                    ],
                ),
                1,
            ),
        ];
        match checks.iter().position(|(got, want)| got != want) {
            None => Ok(()),
            Some(i) => Err(format!(
                "check {i} failed: {checks:?}\n{}",
                lines.join("\n")
            )),
        }
    });
}

/// Why: #334 criterion 2 — a phase cut short still logs its end.
/// What: a phase dropped after one of three items logs one end line with
/// `outcome="cut_short"`, `done=1` and the repo it was on, at warn.
/// Test: this test itself.
#[tokio::test]
#[tracing_test::traced_test]
async fn a_dropped_phase_logs_its_end_as_cut_short() {
    {
        let p = PhaseProgress::start("unit-cut", 3, 0);
        p.begin("acme/slow");
        p.item_done();
    }
    logs_assert(|lines: &[&str]| {
        let ended = count(lines, &["collect phase ended", "phase=\"unit-cut\""]);
        let cut = count(
            lines,
            &[
                "WARN",
                "outcome=\"cut_short\"",
                "repo=acme/slow",
                "done=1",
                "total=3",
            ],
        );
        let progress = count(lines, &["collect phase progress"]);
        if ended == 1 && cut == 1 && progress == 0 {
            Ok(())
        } else {
            Err(format!(
                "ended={ended} cut={cut} progress={progress}\n{}",
                lines.join("\n")
            ))
        }
    });
}

/// Why: #334 criterion 1 — a line at least every 60 s even when no item
/// finishes (one slow repository).
/// What: with a 20 ms heartbeat and no item done, polls (bounded at 10 s, so
/// a loaded host only slows the test) until two `trigger="heartbeat"` lines
/// name the repo in flight. After `finish`, ten more periods add no line.
/// The current-thread runtime of `#[tokio::test]` means the heartbeat task
/// cannot be mid-poll while `finish` aborts it, so the count is exact.
/// Test: this test itself.
#[tokio::test]
#[tracing_test::traced_test]
async fn the_heartbeat_logs_while_no_item_completes() {
    const PERIOD: Duration = Duration::from_millis(20);
    let beats = || {
        let n = std::cell::Cell::new(0);
        logs_assert(|lines: &[&str]| {
            n.set(count(
                lines,
                &[
                    "collect phase progress",
                    "trigger=\"heartbeat\"",
                    "repo=acme/stuck",
                    "done=0",
                ],
            ));
            Ok(())
        });
        n.get()
    };
    let p = PhaseProgress::start_with_heartbeat("unit-beat", 2, 0, PERIOD);
    p.begin("acme/stuck");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while beats() < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "no two heartbeat lines within 10 s; got {}",
            beats()
        );
        tokio::time::sleep(PERIOD).await;
    }
    p.finish(PhaseOutcome::Partial);
    let at_end = beats();
    tokio::time::sleep(PERIOD * 10).await;
    assert_eq!(
        beats(),
        at_end,
        "the heartbeat must stop when the phase ends"
    );
    assert!(logs_contain("outcome=\"partial\""));
}
