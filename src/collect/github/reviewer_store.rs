//! GitHub PR reviewer persistence for the `pr_reviewers` table.
//!
//! Why: the ADO PR fetcher populates `pr_reviewers` via `upsert_pr_reviewer`
//! (in `azdo::pr_fetcher`), but no equivalent existed for GitHub reviews.
//! This module provides the missing GitHub side, writing `(reviewer_id,
//! review_state, submitted_at)` rows for each `GitHubReview` returned by the
//! reviews API. Closes issue #742.
//!
//! What: one free function, [`upsert_github_pr_reviewer`], that maps a
//! `GitHubReview` to a `pr_reviewers` row with `provider='github'` and
//! `vote=NULL`. Row identity is the UNIQUE(pr_id, provider, reviewer_id)
//! index — re-running is idempotent.
//!
//! Test: `upsert_and_roundtrip_github_reviewer` and friends below.

use rusqlite::{params, Connection};
use tracing::debug;

use crate::collect::github::types::GitHubReview;
use crate::core::errors::{Result, TgaError};

/// Upsert a single GitHub review into `pr_reviewers`.
///
/// Why: mirrors `azdo::pr_fetcher::upsert_pr_reviewer` for the GitHub
/// provider; uses INSERT OR REPLACE so re-running collection refreshes the
/// review state without duplicating rows (idempotent by design).
/// What: inserts `provider='github'`, `reviewer_id` = login,
/// `review_state` = state string, `submitted_at` from the review, and
/// `vote=0` (schema default; GitHub has no numeric vote; `review_state`
/// distinguishes GitHub rows from ADO rows), `is_required=0`,
/// `is_container=0` (ADO fields not applicable to GitHub).
/// Test: `upsert_and_roundtrip_github_reviewer` in this module.
///
/// # Errors
///
/// Returns [`TgaError::DbError`] on SQL failure.
pub fn upsert_github_pr_reviewer(
    conn: &Connection,
    pr_db_id: i64,
    review: &GitHubReview,
) -> Result<()> {
    // Reviews from deleted accounts have no user; skip them.
    let login = match review.user.as_ref().map(|u| u.login.as_str()) {
        Some(l) if !l.is_empty() => l.to_string(),
        _ => {
            debug!(
                pr_id = pr_db_id,
                review_id = review.id,
                "skipping GitHub review with missing/empty user login"
            );
            return Ok(());
        }
    };

    // `vote` is INTEGER NOT NULL DEFAULT 0 (the ADO schema constraint);
    // GitHub has no numeric vote — we store 0 (the schema default) and
    // use `review_state` to distinguish GitHub rows from ADO rows.
    conn.execute(
        "INSERT OR REPLACE INTO pr_reviewers \
         (pr_id, provider, reviewer_id, display_name, vote, is_required, is_container, \
          review_state, submitted_at) \
         VALUES (?1, 'github', ?2, NULL, 0, 0, 0, ?3, ?4)",
        params![pr_db_id, login, review.state, review.submitted_at,],
    )
    .map_err(TgaError::from)?;
    Ok(())
}

/// Look up the `id` of a GitHub PR row by `(repository, pr_number)`.
///
/// Why: reviewer storage needs the `pr_reviewers.pr_id` FK, which is the
/// auto-incremented primary key of `pull_requests`. This helper abstracts
/// the query so the caller (reviewer-ingestion loop) is clean.
/// What: queries `pull_requests` for provider='github', returns the rowid.
///       Returns `Ok(None)` when the PR isn't in the DB yet (skip gracefully).
/// Test: `lookup_github_pr_id_returns_none_when_absent` below.
///
/// # Errors
///
/// Returns [`TgaError::DbError`] on SQL failure (e.g. table missing).
pub fn lookup_github_pr_id(
    conn: &Connection,
    repository: &str,
    pr_number: u64,
) -> Result<Option<i64>> {
    let result: rusqlite::Result<i64> = conn.query_row(
        "SELECT id FROM pull_requests \
         WHERE provider = 'github' AND repository = ?1 AND pr_number = ?2",
        params![repository, pr_number as i64],
        |row| row.get(0),
    );
    match result {
        Ok(id) => Ok(Some(id)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(TgaError::from(e)),
    }
}

/// Days a reviewer fetch that answered 403 or 404 keeps its PR out of a
/// capped selection.
///
/// Why: #320 — both statuses need an operator fix (token scope, SAML SSO, a
/// deleted repository or PR), so retrying every run only spends a
/// `review_fetch_max_prs` slot. 10 days, not 7: `failed_at` is taken after
/// the run's selection, so a 7-day hold would expire just before or just
/// after a weekly run's start depending on start-time jitter.
/// What: a PR whose `pr_reviewer_fetch_failures.failed_at` is later than
/// (now − this many days) is skipped; from `failed_at` + this many days on it
/// is selectable again. Weekly runs 6 to 8 days apart: the next run skips
/// the PR and the run after retries it (when the earlier run recorded the
/// failure within 2 days of its start). Daily runs: skipped by the runs of
/// about the next 10 days and retried by the first run that starts at least
/// 10 days after `failed_at`.
/// Test: `crate::collect::github_pipeline::retry_horizon_tests::a_failed_pr_is_selectable_again_once_the_horizon_passes`,
/// `crate::collect::github_pipeline::retry_horizon_tests::a_failed_pr_is_held_for_the_next_weekly_run_across_jitter`.
pub const REVIEW_FETCH_RETRY_HORIZON_DAYS: i64 = 10;

/// Select the GitHub pull requests the reviewer pass should fetch reviews for.
///
/// Why: #245 — the pass selected every PR with no `pr_reviewers` row, ordered
/// by `id`. A PR with zero reviews never gets a row, so it was re-fetched on
/// every run, oldest first; on a large history those PRs used up the rate
/// budget and newer PRs never got reviews. A PR that had a row was never
/// re-read, so reviews added later were lost.
/// What: [`select_review_candidates_at`] with the current UTC time.
/// Test: see [`select_review_candidates_at`].
///
/// # Errors
///
/// Returns [`TgaError::DbError`] on SQL failure.
pub fn select_review_candidates(
    conn: &Connection,
    force_refresh: bool,
    max_prs: u32,
) -> Result<Vec<(i64, String, u64)>> {
    select_review_candidates_at(conn, force_refresh, max_prs, chrono::Utc::now())
}

/// Select review candidates as of `now`.
///
/// Why: #320 — the retry horizon is measured from `now`, and a test needs to
/// set it to probe the horizon's boundary.
/// What: returns `(id, repository, pr_number)` for GitHub PRs whose
/// `reviews_checked_at` is NULL or earlier than their `updated_at`, newest
/// first by `updated_at` (falling back to `created_at`), at most `max_prs`
/// rows (`0` = no cap). With a cap, a PR whose reviewer fetch answered 403 or
/// 404 within the last [`REVIEW_FETCH_RETRY_HORIZON_DAYS`] days is skipped
/// (#320). With `force_refresh` set it returns every GitHub PR, newest first,
/// ignoring the marker, the failure record and the cap — the full re-fetch
/// `--force-refresh-prs` asks for. Timestamps are compared with
/// `julianday()`, so RFC3339 strings with different precision or offset
/// spellings still order correctly.
/// Test: `crate::collect::github_pipeline::review_select_tests` —
/// `a_rate_limited_pass_leaves_the_unfetched_prs_selectable_next_run`,
/// `a_pr_updated_after_its_check_is_selected_again`,
/// `selection_is_newest_first_and_capped`,
/// `force_refresh_selects_every_github_pr_ignoring_marker_and_cap`;
/// `crate::collect::github_pipeline::retry_horizon_tests`.
///
/// # Errors
///
/// Returns [`TgaError::DbError`] on SQL failure.
pub fn select_review_candidates_at(
    conn: &Connection,
    force_refresh: bool,
    max_prs: u32,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<(i64, String, u64)>> {
    // #245: SQLite reads a negative LIMIT as "no limit".
    let capped = !force_refresh && max_prs > 0;
    let limit: i64 = if capped { i64::from(max_prs) } else { -1 };
    let filter = if force_refresh {
        ""
    } else {
        // #245: never checked, or updated since the last check.
        "AND (p.reviews_checked_at IS NULL \
              OR julianday(p.updated_at) > julianday(p.reviews_checked_at)) "
    };
    // #320: under a cap, a PR refused with 403/404 inside the horizon takes
    // no slot. Without a cap every candidate is fetched anyway, so skip none.
    let horizon_filter = if capped {
        "AND NOT EXISTS (SELECT 1 FROM pr_reviewer_fetch_failures f \
                         WHERE f.pr_id = p.id \
                           AND julianday(f.failed_at) > julianday(?2)) "
    } else {
        ""
    };
    let cutoff = (now - chrono::Duration::days(REVIEW_FETCH_RETRY_HORIZON_DAYS))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut args: Vec<&dyn rusqlite::ToSql> = vec![&limit];
    if capped {
        args.push(&cutoff);
    }
    let sql = format!(
        "SELECT p.id, p.repository, p.pr_number \
         FROM pull_requests p \
         WHERE p.provider = 'github' {filter}{horizon_filter}\
         ORDER BY julianday(COALESCE(p.updated_at, p.created_at)) DESC, p.id DESC \
         LIMIT ?1"
    );
    let mut stmt = conn.prepare(&sql).map_err(TgaError::from)?;
    let rows = stmt
        .query_map(args.as_slice(), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)? as u64,
            ))
        })
        .map_err(TgaError::from)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(TgaError::from)?;
    Ok(rows)
}

/// Record that the reviewer pass fetched and stored this PR's reviews.
///
/// Why: #245 — the marker is what stops a PR with zero reviews being
/// re-fetched on every run. It must be written only for a PR whose fetch
/// succeeded; a rate-limited or failed PR keeps its old marker so the next
/// run selects it again.
/// What: sets `reviews_checked_at` to the PR's own `updated_at`, or to
/// `checked_at` (the pass's wall clock) when `updated_at` is NULL. Using the
/// provider's timestamp avoids comparing GitHub's clock with the local one:
/// the PR is selected again only once GitHub reports a later `updated_at`.
/// Test: `crate::collect::github_pipeline::review_select_tests::a_rate_limited_pass_leaves_the_unfetched_prs_selectable_next_run`.
///
/// # Errors
///
/// Returns [`TgaError::DbError`] on SQL failure.
pub fn mark_reviews_checked(conn: &Connection, pr_db_id: i64, checked_at: &str) -> Result<()> {
    conn.execute(
        "UPDATE pull_requests SET reviews_checked_at = COALESCE(updated_at, ?2) WHERE id = ?1",
        params![pr_db_id, checked_at],
    )
    .map_err(TgaError::from)?;
    Ok(())
}

/// Record that this PR's reviewer fetch answered 403 or 404.
///
/// Why: #320 — the reviews-checked marker stays unset for a refused fetch, so
/// without a record the PR took a capped slot on every run and could starve
/// older PRs.
/// What: upserts `pr_reviewer_fetch_failures (pr_id, http_status,
/// failed_at)`; a repeat failure overwrites the status and time.
/// Test: `crate::collect::github_pipeline::retry_horizon_tests::failing_newest_prs_do_not_starve_an_older_pr_under_the_cap`.
///
/// # Errors
///
/// Returns [`TgaError::DbError`] on SQL failure.
pub fn record_review_fetch_failure(
    conn: &Connection,
    pr_db_id: i64,
    http_status: u16,
    failed_at: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO pr_reviewer_fetch_failures (pr_id, http_status, failed_at) \
         VALUES (?1, ?2, ?3) \
         ON CONFLICT(pr_id) DO UPDATE SET \
           http_status = excluded.http_status, failed_at = excluded.failed_at",
        params![pr_db_id, http_status, failed_at],
    )
    .map_err(TgaError::from)?;
    Ok(())
}

/// Delete this PR's failed-fetch record after a successful fetch.
///
/// Why: #320 — a stale record would hold a fetchable PR out of the next
/// capped selection for up to the retry horizon.
/// What: deletes the PR's `pr_reviewer_fetch_failures` row, if any.
/// Test: `crate::collect::github_pipeline::retry_horizon_tests::a_successful_fetch_clears_the_failure_record`.
///
/// # Errors
///
/// Returns [`TgaError::DbError`] on SQL failure.
pub fn clear_review_fetch_failure(conn: &Connection, pr_db_id: i64) -> Result<()> {
    conn.execute(
        "DELETE FROM pr_reviewer_fetch_failures WHERE pr_id = ?1",
        params![pr_db_id],
    )
    .map_err(TgaError::from)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collect::github::types::{GhUser, GitHubReview};
    use crate::core::db::Database;
    use rusqlite::params;

    fn open_db() -> Database {
        Database::open_in_memory().expect("open db")
    }

    /// Seed a pull_requests row so reviewer FK constraints are satisfied.
    fn seed_pr(conn: &Connection, repository: &str, pr_number: i64) -> i64 {
        conn.execute(
            "INSERT INTO pull_requests \
             (provider, repository, pr_number, title, author, state, created_at, commit_shas) \
             VALUES ('github', ?1, ?2, 'T', 'u', 'open', '2024-01-01T00:00:00Z', '[]')",
            params![repository, pr_number],
        )
        .expect("seed pr");
        conn.last_insert_rowid()
    }

    /// Why: basic round-trip ensures `upsert_github_pr_reviewer` writes all
    /// columns and the UNIQUE index allows idempotent re-insertion.
    /// What: upsert a review, read it back, assert all columns, then upsert
    /// again with a different state and confirm the row is replaced (not
    /// duplicated).
    /// Test: this test.
    #[test]
    fn upsert_and_roundtrip_github_reviewer() {
        let db = open_db();
        let conn = db.connection();
        let pr_id = seed_pr(conn, "acme/widget", 42);

        let review = GitHubReview {
            id: 999,
            state: "APPROVED".to_string(),
            user: Some(GhUser {
                login: "octocat".to_string(),
            }),
            submitted_at: Some("2024-06-01T12:00:00Z".to_string()),
        };

        upsert_github_pr_reviewer(conn, pr_id, &review).expect("upsert");

        // Read back and verify all columns.
        let (provider, reviewer_id, review_state, submitted_at, vote): (
            String,
            String,
            String,
            Option<String>,
            i64,
        ) = conn
            .query_row(
                "SELECT provider, reviewer_id, review_state, submitted_at, vote \
                 FROM pr_reviewers WHERE pr_id = ?1",
                params![pr_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .expect("read back");

        assert_eq!(provider, "github");
        assert_eq!(reviewer_id, "octocat");
        assert_eq!(review_state, "APPROVED");
        assert_eq!(submitted_at.as_deref(), Some("2024-06-01T12:00:00Z"));
        // vote is stored as 0 (schema default) — GitHub has no numeric vote;
        // review_state distinguishes GitHub rows from ADO rows.
        assert_eq!(vote, 0, "GitHub reviewer vote must be 0 (schema default)");

        // Idempotent upsert: update state, confirm single row.
        let review2 = GitHubReview {
            id: 999,
            state: "CHANGES_REQUESTED".to_string(),
            user: Some(GhUser {
                login: "octocat".to_string(),
            }),
            submitted_at: Some("2024-06-02T12:00:00Z".to_string()),
        };
        upsert_github_pr_reviewer(conn, pr_id, &review2).expect("re-upsert");

        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pr_reviewers WHERE pr_id = ?1",
                params![pr_id],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(count, 1, "UPSERT must not duplicate the reviewer row");

        let new_state: String = conn
            .query_row(
                "SELECT review_state FROM pr_reviewers WHERE pr_id = ?1",
                params![pr_id],
                |r| r.get(0),
            )
            .expect("read state");
        assert_eq!(new_state, "CHANGES_REQUESTED");
    }

    /// Why: reviews from deleted GitHub accounts have no user object; we must
    /// skip them gracefully rather than inserting a NULL reviewer_id that
    /// violates the NOT NULL constraint.
    /// What: upsert a review with `user: None`, assert no row is written.
    /// Test: this test.
    #[test]
    fn upsert_skips_review_with_missing_user() {
        let db = open_db();
        let conn = db.connection();
        let pr_id = seed_pr(conn, "acme/widget", 99);

        let review = GitHubReview {
            id: 1,
            state: "COMMENTED".to_string(),
            user: None,
            submitted_at: None,
        };
        upsert_github_pr_reviewer(conn, pr_id, &review).expect("should not error");

        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pr_reviewers WHERE pr_id = ?1",
                params![pr_id],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(
            count, 0,
            "no row should be written for a review with no user"
        );
    }

    /// Why: the lookup helper must return None when the PR isn't in the DB,
    /// rather than propagating a rusqlite::Error::QueryReturnedNoRows.
    /// What: query against an empty DB.
    /// Test: this test.
    #[test]
    fn lookup_github_pr_id_returns_none_when_absent() {
        let db = open_db();
        let result = lookup_github_pr_id(db.connection(), "acme/widget", 42).expect("no sql error");
        assert!(result.is_none());
    }

    /// Why: after a PR is seeded, lookup_github_pr_id must return its rowid.
    /// What: seed a PR, then call the helper.
    /// Test: this test.
    #[test]
    fn lookup_github_pr_id_finds_seeded_pr() {
        let db = open_db();
        let conn = db.connection();
        let pr_id = seed_pr(conn, "org/repo", 7);
        let found = lookup_github_pr_id(conn, "org/repo", 7).expect("no sql error");
        assert_eq!(found, Some(pr_id));
    }
}
