//! The `collect_run_reviewer_faults` table: one row per `tga collect` (#314).
//!
//! Why: #314 made a reviewer-fetch HTTP 403 non-fatal. A demoted failure with
//! no persisted count is how #146's 20,916 dropped fetches went unnoticed, so
//! each run records how many reviewer fetches it dropped and why.
//! What: [`begin_collect_run`] inserts the row when the run starts;
//! [`finish_collect_run`] stamps `finished_at` and the reviewer counts when it
//! ends, on success and on error. A row with no `finished_at` is a run that
//! died before it returned.
//! Test: `core::db::collect_run_faults::tests`,
//! `commands::collect::tests::a_collect_that_fails_still_writes_its_run_row`.

use chrono::{SecondsFormat, Utc};
use rusqlite::params;

use crate::core::db::Database;
use crate::core::errors::{Result, TgaError};

/// How many reviewer fetches one run dropped, by cause.
///
/// Why: #314 AC3 — the run row stores these three counts.
/// What: `failed_403` and `failed_404` count fetches GitHub answered with that
/// status; `failed_other` counts every other failed fetch, including one with
/// no HTTP status. Rate-limited pull requests are not counted.
/// Test: `collect::github::fetch_faults::tests::counts_split_403_404_and_everything_else`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReviewerFaultCounts {
    /// Fetches answered HTTP 403 (token scope or SAML SSO); non-fatal.
    pub failed_403: usize,
    /// Fetches answered HTTP 404 (PR or repository gone); non-fatal.
    pub failed_404: usize,
    /// Every other failed fetch (5xx, 401, 410, transport, no status); fatal.
    pub failed_other: usize,
}

/// Insert the row for a run that is starting and return its `run_id`.
///
/// What: `started_at` is the UTC wall clock (RFC 3339, millisecond precision,
/// `Z` suffix); `reviewer_pass_ran` is 0 and every other column NULL until
/// [`finish_collect_run`].
/// Test: `tests::begin_inserts_an_unfinished_row_per_run`.
///
/// # Errors
///
/// Returns [`TgaError::DbError`] if the insert fails.
pub fn begin_collect_run(db: &Database) -> Result<i64> {
    let conn = db.connection();
    conn.execute(
        "INSERT INTO collect_run_reviewer_faults (started_at) VALUES (?1)",
        params![now_utc()],
    )
    .map_err(TgaError::from)?;
    Ok(conn.last_insert_rowid())
}

/// Stamp `finished_at` and the reviewer counts on run `run_id`.
///
/// What: `reviewer = None` means no reviewer pass ran (no GitHub provider, or
/// `fetch_pr_reviews` off, the run failed before the pass, or the pass failed
/// before it could fetch — candidate query or client init): the counts stay
/// NULL and `reviewer_pass_ran` 0. `Some` sets `reviewer_pass_ran` to 1 and
/// writes the three counts, zeros included.
/// Test: `tests::finish_records_null_zero_or_the_counts`,
/// `tests::finishing_an_unknown_run_is_an_error`.
///
/// # Errors
///
/// Returns [`TgaError::DbError`] if the update fails or matches no row.
pub fn finish_collect_run(
    db: &Database,
    run_id: i64,
    reviewer: Option<ReviewerFaultCounts>,
) -> Result<()> {
    let ran = i64::from(reviewer.is_some());
    let count = |f: fn(&ReviewerFaultCounts) -> usize| {
        reviewer
            .as_ref()
            .map(|c| i64::try_from(f(c)).unwrap_or(i64::MAX))
    };
    let updated = db
        .connection()
        .execute(
            "UPDATE collect_run_reviewer_faults \
             SET finished_at = ?2, reviewer_pass_ran = ?3, \
                 failed_403 = ?4, failed_404 = ?5, failed_other = ?6 \
             WHERE run_id = ?1",
            params![
                run_id,
                now_utc(),
                ran,
                count(|c| c.failed_403),
                count(|c| c.failed_404),
                count(|c| c.failed_other),
            ],
        )
        .map_err(TgaError::from)?;
    if updated == 0 {
        return Err(TgaError::from(rusqlite::Error::QueryReturnedNoRows));
    }
    Ok(())
}

/// The UTC wall clock in the table's ISO-8601 spelling.
fn now_utc() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
#[path = "collect_run_faults_tests.rs"]
mod tests;
