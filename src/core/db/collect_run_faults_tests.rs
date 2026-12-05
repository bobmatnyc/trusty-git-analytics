//! Tests for the `collect_run_reviewer_faults` row writer (#314).
//!
//! Why: the row is the only persisted record of how many reviewer fetches a
//! run dropped; NULL versus 0 carries meaning ("pass never ran" versus "ran
//! clean"), and a run that ends in error must still finish its row.
//! What: in-memory database at head; begin a run, finish it, read the row.
//! Test: this module.

use super::{begin_collect_run, finish_collect_run, ReviewerFaultCounts};
use crate::core::db::Database;

/// `(started_at, finished_at, reviewer_pass_ran, failed_403, failed_404,
/// failed_other)` of one row.
type Row = (
    String,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

fn row(db: &Database, run_id: i64) -> Row {
    db.connection()
        .query_row(
            "SELECT started_at, finished_at, reviewer_pass_ran, failed_403, failed_404, \
             failed_other FROM collect_run_reviewer_faults WHERE run_id = ?1",
            [run_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .expect("read run row")
}

/// Why: #314 AC3 — a row exists from the moment the run starts, so a run
/// that dies mid-way leaves a row with no `finished_at`.
/// What: begins two runs. Asserts increasing ids, a UTC ISO-8601
/// `started_at`, NULL `finished_at` and counts, and `reviewer_pass_ran` 0.
/// Test: this test.
#[test]
fn begin_inserts_an_unfinished_row_per_run() {
    let db = Database::open_in_memory().expect("db");
    let a = begin_collect_run(&db).expect("begin a");
    let b = begin_collect_run(&db).expect("begin b");
    assert!(b > a, "one row per invocation: {a} then {b}");
    let (started, finished, ran, f403, f404, other) = row(&db, a);
    assert!(
        chrono::DateTime::parse_from_rfc3339(&started).is_ok() && started.ends_with('Z'),
        "started_at is UTC ISO-8601: {started}"
    );
    assert_eq!(finished, None);
    assert_eq!(ran, Some(0));
    assert_eq!((f403, f404, other), (None, None, None));
}

/// Why: #314 AC3 — counts are NULL when no reviewer pass ran, 0 when it ran
/// clean, and the tallies otherwise.
/// What: three runs finished with `None`, all-zero counts, and 3 / 1 / 2.
/// Asserts `finished_at` is set on each and the columns match.
/// Test: this test.
#[test]
fn finish_records_null_zero_or_the_counts() {
    let db = Database::open_in_memory().expect("db");

    let not_run = begin_collect_run(&db).expect("begin");
    finish_collect_run(&db, not_run, None).expect("finish");
    let (_, finished, ran, f403, f404, other) = row(&db, not_run);
    assert!(finished.is_some(), "finished_at is set");
    assert_eq!(ran, Some(0));
    assert_eq!((f403, f404, other), (None, None, None));

    let clean = begin_collect_run(&db).expect("begin");
    finish_collect_run(&db, clean, Some(ReviewerFaultCounts::default())).expect("finish");
    let (_, _, ran, f403, f404, other) = row(&db, clean);
    assert_eq!(ran, Some(1));
    assert_eq!((f403, f404, other), (Some(0), Some(0), Some(0)));

    let faulty = begin_collect_run(&db).expect("begin");
    let counts = ReviewerFaultCounts {
        failed_403: 3,
        failed_404: 1,
        failed_other: 2,
    };
    finish_collect_run(&db, faulty, Some(counts)).expect("finish");
    let (_, _, ran, f403, f404, other) = row(&db, faulty);
    assert_eq!(ran, Some(1));
    assert_eq!((f403, f404, other), (Some(3), Some(1), Some(2)));
}

/// Why: a finish against a row that does not exist must be an error, not a
/// silent no-op, so the caller's warning names the lost row.
/// What: finishes run id 999 on an empty table. Asserts `Err`.
/// Test: this test.
#[test]
fn finishing_an_unknown_run_is_an_error() {
    let db = Database::open_in_memory().expect("db");
    assert!(finish_collect_run(&db, 999, None).is_err());
}
