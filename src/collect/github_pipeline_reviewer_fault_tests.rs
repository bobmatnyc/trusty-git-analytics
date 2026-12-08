//! #314: reviewer-fetch faults — a 403 is a named warning, every other
//! failure stays fatal, and each outcome is counted for the run row.
//!
//! Why: demoting the 403 arm is a fail-open change. These tests pin the
//! demoted arm, each fatal arm, the reviews-checked marker of a 403'd PR, and
//! the counts `collect_run_reviewer_faults` stores. They feed outcomes to
//! [`super::record_review_outcomes`] directly, so they need no mock server;
//! the HTTP-level versions live in `github_pipeline::tests`.
//! What: seeds GitHub PRs in an in-memory database and asserts on the
//! resulting `CollectionStats` and `pull_requests.reviews_checked_at`.
//! Test: this module.

use rusqlite::{params, Connection};

use super::{ingest_reviews, record_review_outcomes, ReviewFetch};
use crate::collect::collector::CollectionStats;
use crate::collect::github::reviewer_store::select_review_candidates;
use crate::collect::github::GitHubClient;
use crate::core::config::GithubConfig;
use crate::core::db::{Database, ReviewerFaultCounts};

const CHECKED_AT: &str = "2024-06-01T00:00:00.000Z";

/// Seed a GitHub PR in `acme/widgets` with `updated_at` and a marker.
fn seed(conn: &Connection, pr_number: i64, updated_at: &str, marker: Option<&str>) -> i64 {
    conn.execute(
        "INSERT INTO pull_requests \
         (provider, repository, pr_number, title, author, state, created_at, commit_shas, \
          updated_at, reviews_checked_at) \
         VALUES ('github', 'acme/widgets', ?1, 'T', 'u', 'open', \
                 '2024-01-01T00:00:00+00:00', '[]', ?2, ?3)",
        params![pr_number, updated_at, marker],
    )
    .expect("seed pr");
    conn.last_insert_rowid()
}

fn marker(conn: &Connection, pr_number: i64) -> Option<String> {
    conn.query_row(
        "SELECT reviews_checked_at FROM pull_requests WHERE pr_number = ?1",
        params![pr_number],
        |r| r.get(0),
    )
    .expect("read marker")
}

fn failed(status: Option<u16>) -> ReviewFetch {
    ReviewFetch::Failed {
        status,
        rate_limited: false,
        message: format!("{status:?}"),
    }
}

/// Why: #314 fail-open check (a) and (b) — a reviewer 403 must not fail the
/// stage, must be counted, and must leave the PR's `reviews_checked_at`
/// untouched so the next `tga collect` selects it again.
/// What: PR 1 is fetched with zero reviews; PR 2 (checked before, updated
/// since) and PR 3 (never checked) answer 403. Asserts no stage failure, one
/// warning naming both PRs, counts 2 / 0 / 0, PR 2's old marker unchanged,
/// PR 3 still unmarked, and the next selection is exactly PRs 3 and 2.
/// Test: this test. On the pre-#314 rule the 403s fail the stage.
#[test]
fn a_reviewer_403_is_a_warning_keeps_the_marker_and_is_reselected() {
    let mut db = Database::open_in_memory().expect("open db");
    let old_marker = "2024-01-15T00:00:00+00:00";
    let ids = {
        let conn = db.connection();
        [
            seed(conn, 1, "2024-01-01T00:00:00+00:00", None),
            seed(conn, 2, "2024-02-01T00:00:00+00:00", Some(old_marker)),
            seed(conn, 3, "2024-03-01T00:00:00+00:00", None),
        ]
    };
    let repo = || "acme/widgets".to_string();
    let outcomes = vec![
        (ids[0], repo(), 1, ReviewFetch::Fetched(Vec::new())),
        (ids[1], repo(), 2, failed(Some(403))),
        (ids[2], repo(), 3, failed(Some(403))),
    ];

    let mut stats = CollectionStats::default();
    record_review_outcomes(&mut db, outcomes, 3, CHECKED_AT, Vec::new(), &mut stats);

    assert!(
        stats.stage_failures().is_empty(),
        "a reviewer 403 must not fail the stage; got: {:?}",
        stats.errors
    );
    assert_eq!(
        stats.errors.len(),
        1,
        "one named warning: {:?}",
        stats.errors
    );
    let msg = &stats.errors[0].message;
    for needle in ["2 of 3", "HTTP 403", "acme/widgets#2, acme/widgets#3"] {
        assert!(msg.contains(needle), "missing `{needle}` in: {msg}");
    }
    assert_eq!(
        stats.reviewer_faults,
        Some(ReviewerFaultCounts {
            failed_403: 2,
            failed_404: 0,
            failed_other: 0,
        })
    );

    let conn = db.connection();
    assert!(marker(conn, 1).is_some(), "the fetched PR is marked");
    assert_eq!(
        marker(conn, 2).as_deref(),
        Some(old_marker),
        "a 403 must not move the marker"
    );
    assert_eq!(marker(conn, 3), None, "a 403 must not set a marker");
    let next: Vec<u64> = select_review_candidates(conn, false, 0)
        .expect("select")
        .into_iter()
        .map(|(_, _, n)| n)
        .collect();
    assert_eq!(next, vec![3, 2], "the 403'd PRs are selected next run");
}

/// Why: #314 AC2 — 5xx, 401, 410 and a status-less failure stay fatal, and
/// AC3 counts each of them as `failed_other` beside the 403 and 404 counts.
/// What: outcomes 500, 401, 410, no status, 404 and 403. Asserts exactly one
/// stage failure (naming the four fatal PRs), the 404 and 403 warnings, and
/// counts 1 / 1 / 4. No fatal PR gets a marker.
/// Test: this test. Catches a demotion that widens past 403.
#[test]
fn every_other_reviewer_failure_still_fails_the_stage_and_counts_as_other() {
    let mut db = Database::open_in_memory().expect("open db");
    let statuses = [Some(500), Some(401), Some(410), None, Some(404), Some(403)];
    let outcomes: Vec<_> = {
        let conn = db.connection();
        statuses
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let n = i as i64 + 1;
                let id = seed(conn, n, "2024-02-01T00:00:00+00:00", None);
                (id, "acme/widgets".to_string(), n as u64, failed(*s))
            })
            .collect()
    };

    let mut stats = CollectionStats::default();
    record_review_outcomes(&mut db, outcomes, 6, CHECKED_AT, Vec::new(), &mut stats);

    let failures = stats.stage_failures();
    assert_eq!(failures.len(), 1, "one stage failure: {:?}", stats.errors);
    let msg = &failures[0].message;
    for needle in [
        "4 of 6",
        "acme/widgets#1 (HTTP 500)",
        "acme/widgets#2 (HTTP 401)",
        "acme/widgets#3 (HTTP 410)",
        "acme/widgets#4 (no HTTP status)",
    ] {
        assert!(msg.contains(needle), "missing `{needle}` in: {msg}");
    }
    assert!(!msg.contains("#5"), "the 404 is not fatal: {msg}");
    assert!(!msg.contains("#6"), "the 403 is not fatal: {msg}");
    assert_eq!(stats.errors.len(), 3, "404 + 403 warnings + 1 failure");
    assert_eq!(
        stats.reviewer_faults,
        Some(ReviewerFaultCounts {
            failed_403: 1,
            failed_404: 1,
            failed_other: 4,
        })
    );
    let conn = db.connection();
    for n in 1..=6 {
        assert_eq!(marker(conn, n), None, "PR {n} failed; no marker");
    }
}

/// Why: #314 AC3 — a pass that ran and failed nothing records 0 / 0 / 0, not
/// NULL; NULL is reserved for a run whose reviewer pass never ran.
/// What: one fetched PR. Asserts no faults and counts of zero.
/// Test: this test.
#[test]
fn a_clean_reviewer_pass_counts_zero() {
    let mut db = Database::open_in_memory().expect("open db");
    let id = seed(db.connection(), 1, "2024-02-01T00:00:00+00:00", None);
    let outcomes = vec![(
        id,
        "acme/widgets".to_string(),
        1,
        ReviewFetch::Fetched(Vec::new()),
    )];
    let mut stats = CollectionStats::default();
    record_review_outcomes(&mut db, outcomes, 1, CHECKED_AT, Vec::new(), &mut stats);
    assert!(stats.errors.is_empty(), "{:?}", stats.errors);
    assert_eq!(stats.reviewer_faults, Some(ReviewerFaultCounts::default()));
}

/// Why: #314 AC3 — a reviewer pass that ran but had nothing to fetch ran
/// clean, so its run row must read 0 / 0 / 0, not NULL.
/// What: an empty database; the pass selects no PR and returns before any
/// client is built. Asserts counts of zero and no fault.
/// Test: this test.
#[tokio::test]
async fn a_reviewer_pass_with_no_candidates_counts_zero() {
    let mut db = Database::open_in_memory().expect("open db");
    let mut stats = CollectionStats::default();
    super::fetch_and_store_github_reviewers(
        &mut db,
        &GithubConfig::default(),
        false,
        &mut stats,
        &crate::collect::github::budget::RunBudget::default(),
    )
    .await;
    assert!(stats.errors.is_empty(), "{:?}", stats.errors);
    assert_eq!(stats.reviewer_faults, Some(ReviewerFaultCounts::default()));
}

/// Why: #314 AC3 — counts are 0 only when the pass ran clean. A pass that
/// fails before it can fetch (here: the candidate query) must leave the
/// counts NULL, or its row reads the same as a clean pass.
/// What: drops `pull_requests` so `select_review_candidates` errors. Asserts
/// one stage failure and `reviewer_faults` still `None`.
/// Test: this test. Fails on 15830f5, which set 0 / 0 / 0 before the query.
#[tokio::test]
async fn a_failed_candidate_query_leaves_the_counts_unset() {
    let mut db = Database::open_in_memory().expect("open db");
    db.connection()
        .execute_batch("PRAGMA foreign_keys = OFF; DROP TABLE pull_requests;")
        .expect("drop pull_requests");
    let mut stats = CollectionStats::default();
    super::fetch_and_store_github_reviewers(
        &mut db,
        &GithubConfig::default(),
        false,
        &mut stats,
        &crate::collect::github::budget::RunBudget::default(),
    )
    .await;
    assert_eq!(
        stats.stage_failures().len(),
        1,
        "the failed query fails the stage: {:?}",
        stats.errors
    );
    assert_eq!(
        stats.reviewer_faults, None,
        "a pass that never fetched records no counts"
    );
}

/// Why: #314 AC2 — a status-less failure (`status: None`) must stay fatal
/// through the real `ingest_reviews` path, not only in the tally.
/// What: a PR whose stored slug has no `/` fails before any request is sent,
/// so this drives `ingest_reviews` without a server. Asserts one stage
/// failure and counts 0 / 0 / 1.
/// Test: this test.
#[tokio::test]
async fn a_status_less_reviewer_failure_fails_the_stage_through_ingest() {
    let mut db = Database::open_in_memory().expect("open db");
    let id = {
        let conn = db.connection();
        conn.execute(
            "INSERT INTO pull_requests \
             (provider, repository, pr_number, title, author, state, created_at, commit_shas) \
             VALUES ('github', 'noslash', 9, 'T', 'u', 'open', '2024-01-01T00:00:00Z', '[]')",
            [],
        )
        .expect("seed pr");
        conn.last_insert_rowid()
    };
    let client = GitHubClient::new_for_reviews(&GithubConfig::default()).expect("client builds");
    let prs = vec![(id, "noslash".to_string(), 9)];
    let mut stats = CollectionStats::default();
    ingest_reviews(&mut db, &client, 1, &prs, &mut stats).await;

    assert_eq!(
        stats.stage_failures().len(),
        1,
        "a status-less failure stays fatal: {:?}",
        stats.errors
    );
    assert_eq!(
        stats.reviewer_faults,
        Some(ReviewerFaultCounts {
            failed_403: 0,
            failed_404: 0,
            failed_other: 1,
        })
    );
}
