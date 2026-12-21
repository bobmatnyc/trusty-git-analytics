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
/// What: a 20 ms heartbeat over a 150 ms wait with no item done logs at
/// least two `trigger="heartbeat"` lines naming the repo in flight, and none
/// after the phase ends.
/// Test: this test itself.
#[tokio::test]
#[tracing_test::traced_test]
async fn the_heartbeat_logs_while_no_item_completes() {
    let p = PhaseProgress::start_with_heartbeat("unit-beat", 2, 0, Duration::from_millis(20));
    p.begin("acme/stuck");
    tokio::time::sleep(Duration::from_millis(150)).await;
    p.finish(PhaseOutcome::Partial);
    let at_end = std::cell::Cell::new(0);
    logs_assert(|lines: &[&str]| {
        at_end.set(count(lines, &["trigger=\"heartbeat\""]));
        Ok(())
    });
    let at_end = at_end.get();
    tokio::time::sleep(Duration::from_millis(80)).await;
    logs_assert(|lines: &[&str]| {
        let beats = count(
            lines,
            &[
                "collect phase progress",
                "trigger=\"heartbeat\"",
                "repo=acme/stuck",
                "done=0",
            ],
        );
        let ended = count(lines, &["collect phase ended", "outcome=\"partial\""]);
        if beats >= 2 && beats == at_end && ended == 1 {
            Ok(())
        } else {
            Err(format!("beats={beats} at_end={at_end} ended={ended}"))
        }
    });
}
