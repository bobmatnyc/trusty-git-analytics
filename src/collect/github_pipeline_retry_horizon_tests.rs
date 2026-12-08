//! #320: reviewer fetches that keep failing must not starve older pull
//! requests under `review_fetch_max_prs`.
//!
//! Why: a 403 or 404 leaves `reviews_checked_at` unset (#245, #314), so the
//! failing pull request was selected again on every run. When the newest
//! `cap` candidates all fail, no older candidate is ever reached.
//! What: drives two whole reviewer runs (selection, then
//! [`super::ingest_reviews`] against a mock) and checks that the second run
//! reaches the older pull request.
//! Test: this module.

use rusqlite::{params, Connection};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::{ingest_reviews, record_review_outcomes, ReviewFetch};
use crate::collect::collector::CollectionStats;
use crate::collect::github::reviewer_store::{
    select_review_candidates, select_review_candidates_at, REVIEW_FETCH_RETRY_HORIZON_DAYS,
};
use crate::collect::github::GitHubClient;
use crate::core::config::GithubConfig;
use crate::core::db::{Database, ReviewerFaultCounts};

/// The wall clock the record-level tests hand to `record_review_outcomes`.
const FAILED_AT: &str = "2024-06-01T00:00:00.000Z";

/// `FAILED_AT` plus `days`, plus `millis` milliseconds.
fn after_failure(days: i64, millis: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(FAILED_AT)
        .expect("parse")
        .with_timezone(&chrono::Utc)
        + chrono::Duration::days(days)
        + chrono::Duration::milliseconds(millis)
}

/// The PR numbers a selection as of `now` returns, in order.
fn selected_at(
    conn: &Connection,
    force: bool,
    cap: u32,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<u64> {
    select_review_candidates_at(conn, force, cap, now)
        .expect("select")
        .into_iter()
        .map(|(_, _, n)| n)
        .collect()
}

/// `(pr_number, http_status, failed_at)` for every failed-fetch record.
fn failure_rows(conn: &Connection) -> Vec<(i64, i64, String)> {
    let mut stmt = conn
        .prepare(
            "SELECT p.pr_number, f.http_status, f.failed_at \
             FROM pr_reviewer_fetch_failures f JOIN pull_requests p ON p.id = f.pr_id \
             ORDER BY p.pr_number",
        )
        .expect("prepare");
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

fn failed(status: Option<u16>) -> ReviewFetch {
    ReviewFetch::Failed {
        status,
        rate_limited: false,
        message: format!("{status:?}"),
    }
}

/// Seed PRs 1..=n (PR n newest) and return their ids, oldest first.
fn seed_n(conn: &Connection, n: i64) -> Vec<i64> {
    (1..=n)
        .map(|i| seed(conn, i, &format!("2024-{i:02}-01T00:00:00+00:00")))
        .collect()
}

/// Seed a GitHub PR in `acme/widgets` with the given `updated_at`.
fn seed(conn: &Connection, pr_number: i64, updated_at: &str) -> i64 {
    conn.execute(
        "INSERT INTO pull_requests \
         (provider, repository, pr_number, title, author, state, created_at, commit_shas, \
          updated_at) \
         VALUES ('github', 'acme/widgets', ?1, 'T', 'u', 'open', \
                 '2024-01-01T00:00:00+00:00', '[]', ?2)",
        params![pr_number, updated_at],
    )
    .expect("seed pr");
    conn.last_insert_rowid()
}

/// The `reviews_checked_at` marker of PR `pr_number`.
fn marker(conn: &Connection, pr_number: i64) -> Option<String> {
    conn.query_row(
        "SELECT reviews_checked_at FROM pull_requests WHERE pr_number = ?1",
        params![pr_number],
        |r| r.get(0),
    )
    .expect("read marker")
}

/// Why: #320 acceptance criterion 2 — with `cap` newest PRs that always
/// answer 403 and one older PR that answers 200, the older PR was never
/// fetched: every run spent all `cap` slots on the same failing PRs.
/// What: cap 3; PRs 2, 3, 4 (newest) answer a plain 403 (no rate-limit
/// headers), PR 1 (oldest) answers 200 with one review. Runs the reviewer pass
/// twice, each run selecting with the cap and then ingesting. Asserts that
/// after the second run PR 1 has its reviews-checked marker and its reviewer
/// row.
/// Test: this test itself. On b7dfddf the second run selects PRs 4, 3, 2
/// again and PR 1 stays unmarked.
#[tokio::test]
async fn failing_newest_prs_do_not_starve_an_older_pr_under_the_cap() {
    const CAP: u32 = 3;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/1/reviews"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                "id": 1, "state": "APPROVED", "user": { "login": "alice" }
            }])),
        )
        .mount(&server)
        .await;
    for n in [2, 3, 4] {
        Mock::given(method("GET"))
            .and(path(format!("/repos/acme/widgets/pulls/{n}/reviews")))
            .respond_with(
                ResponseTemplate::new(403)
                    .set_body_json(serde_json::json!({ "message": "Resource protected by SAML" })),
            )
            .mount(&server)
            .await;
    }

    let mut db = Database::open_in_memory().expect("open db");
    {
        let conn = db.connection();
        seed(conn, 1, "2024-01-01T00:00:00+00:00");
        seed(conn, 2, "2024-02-01T00:00:00+00:00");
        seed(conn, 3, "2024-03-01T00:00:00+00:00");
        seed(conn, 4, "2024-04-01T00:00:00+00:00");
    }
    let client = GitHubClient::new_for_reviews(&GithubConfig::default())
        .expect("client builds")
        .with_api_base(server.uri());

    for run in 1..=2 {
        let prs = select_review_candidates(db.connection(), false, CAP).expect("select");
        let mut stats = CollectionStats::default();
        ingest_reviews(&mut db, &client, 1, &prs, &mut stats).await;
        assert!(
            stats.stage_failures().is_empty(),
            "run {run}: a reviewer 403 must not fail the stage; got: {:?}",
            stats.errors
        );
    }

    let conn = db.connection();
    assert!(
        marker(conn, 1).is_some(),
        "after two runs the older PR must have been fetched and marked"
    );
    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pr_reviewers r JOIN pull_requests p ON p.id = r.pr_id \
             WHERE p.pr_number = 1",
            [],
            |r| r.get(0),
        )
        .expect("count reviewer rows");
    assert_eq!(rows, 1, "the older PR's review must be stored");
}

/// Why: #320 — only a 403 or 404 earns a failed-fetch record; 5xx and every
/// other class keep retrying every run. Criterion 3: the #314 per-run counts
/// still count every attempted failed fetch. `cap = 0` and
/// `--force-refresh-prs` selection is unchanged.
/// What: PRs 1..4 answer fetched, 500, 404, 403. Asserts counts 1 / 1 / 1,
/// records for PRs 3 (404) and 4 (403) only, a capped selection of PR 2 alone,
/// an uncapped selection of PRs 4, 3, 2, and a forced selection of all four.
/// Test: this test itself.
#[test]
fn only_403_and_404_are_held_back_and_every_failure_is_still_counted() {
    let mut db = Database::open_in_memory().expect("open db");
    let ids = seed_n(db.connection(), 4);
    let repo = || "acme/widgets".to_string();
    let outcomes = vec![
        (ids[0], repo(), 1, ReviewFetch::Fetched(Vec::new())),
        (ids[1], repo(), 2, failed(Some(500))),
        (ids[2], repo(), 3, failed(Some(404))),
        (ids[3], repo(), 4, failed(Some(403))),
    ];
    let mut stats = CollectionStats::default();
    record_review_outcomes(&mut db, outcomes, 4, FAILED_AT, Vec::new(), &mut stats);

    assert_eq!(
        stats.reviewer_faults,
        Some(ReviewerFaultCounts {
            failed_403: 1,
            failed_404: 1,
            failed_other: 1,
        })
    );
    let conn = db.connection();
    assert_eq!(
        failure_rows(conn),
        vec![
            (3, 404, FAILED_AT.to_string()),
            (4, 403, FAILED_AT.to_string()),
        ]
    );
    let now = after_failure(0, 1);
    assert_eq!(selected_at(conn, false, 10, now), vec![2], "capped");
    assert_eq!(selected_at(conn, false, 0, now), vec![4, 3, 2], "cap 0");
    assert_eq!(selected_at(conn, true, 1, now), vec![4, 3, 2, 1], "forced");
}

/// Why: #320 — a held-back PR must come back once the retry horizon passes,
/// and the boundary must be exact so the horizon is the documented one.
/// What: PR 2 (newer) answers 403 at `FAILED_AT`; cap 1. One millisecond
/// before `FAILED_AT` + horizon the selection is PR 1; at the boundary it is
/// PR 2 again. A repeat 403 on that retry moves `failed_at` and holds PR 2
/// back again.
/// Test: this test itself.
#[test]
fn a_failed_pr_is_selectable_again_once_the_horizon_passes() {
    assert_eq!(
        REVIEW_FETCH_RETRY_HORIZON_DAYS, 10,
        "the documented horizon"
    );
    let mut db = Database::open_in_memory().expect("open db");
    let ids = seed_n(db.connection(), 2);
    let fail_at = |at: &str, db: &mut Database| {
        let mut stats = CollectionStats::default();
        let o = vec![(ids[1], "acme/widgets".to_string(), 2, failed(Some(403)))];
        record_review_outcomes(db, o, 1, at, Vec::new(), &mut stats);
    };
    fail_at(FAILED_AT, &mut db);

    let h = REVIEW_FETCH_RETRY_HORIZON_DAYS;
    let conn = db.connection();
    assert_eq!(selected_at(conn, false, 1, after_failure(h, -1)), vec![1]);
    assert_eq!(selected_at(conn, false, 1, after_failure(h, 0)), vec![2]);

    let again = "2024-06-11T00:00:00.000Z";
    fail_at(again, &mut db);
    let conn = db.connection();
    assert_eq!(failure_rows(conn), vec![(2, 403, again.to_string())]);
    assert_eq!(selected_at(conn, false, 1, after_failure(h, 0)), vec![1]);
}

/// Why: #320 finding A — production runs weekly with start-time jitter, and
/// `failed_at` is taken after the run's selection. The hold must cover the
/// next weekly run wherever in its 6-to-8-day window it starts, and end
/// before the run after.
/// What: run N starts 3 hours before it records PR 2's 403 at `FAILED_AT`
/// (a long selection). With cap 1, a run starting 6 days or 8 days after run
/// N selects PR 1; a run starting 12 days after run N (two short weekly gaps)
/// selects PR 2 again.
/// Test: this test itself. Fails with a 7-day horizon at the 8-day end.
#[test]
fn a_failed_pr_is_held_for_the_next_weekly_run_across_jitter() {
    let mut db = Database::open_in_memory().expect("open db");
    let ids = seed_n(db.connection(), 2);
    let mut stats = CollectionStats::default();
    let o = vec![(ids[1], "acme/widgets".to_string(), 2, failed(Some(403)))];
    record_review_outcomes(&mut db, o, 1, FAILED_AT, Vec::new(), &mut stats);

    let three_hours = 3 * 60 * 60 * 1000;
    let run_n_start = |days: i64| after_failure(days, -three_hours);
    let conn = db.connection();
    assert_eq!(selected_at(conn, false, 1, run_n_start(6)), vec![1], "6 d");
    assert_eq!(selected_at(conn, false, 1, run_n_start(8)), vec![1], "8 d");
    assert_eq!(
        selected_at(conn, false, 1, run_n_start(12)),
        vec![2],
        "12 d"
    );
}

/// Why: #320 finding B — a rate-limit 403 is transient. GitHub sends some
/// secondary-rate-limit 403s with no rate-limit header, naming the limit only
/// in the body. Holding those for the horizon would starve PRs that one
/// burst touched; they must retry next run like before.
/// What: one pass at concurrency 1 where PR 2 answers a header-less 403 with
/// GitHub's documented secondary-rate-limit body and PR 1 a plain permission
/// 403. Asserts only PR 1 gets a failed-fetch record, both count as 403s
/// (#314), no stage fails, and a capped selection right after picks PR 2.
/// Test: this test itself.
#[tokio::test]
async fn a_rate_limit_403_is_not_held_but_a_permission_403_is() {
    let server = MockServer::start().await;
    let bodies = [
        (
            1,
            "Resource protected by organization SAML enforcement. You must grant your \
             Personal Access token access to this organization.",
        ),
        (
            2,
            "You have exceeded a secondary rate limit. Please wait a few minutes before \
             you try again. If you reach out to GitHub Support for help, please include \
             the request ID 0000:0000:0000000:0000000:00000000.",
        ),
    ];
    for (n, message) in bodies {
        Mock::given(method("GET"))
            .and(path(format!("/repos/acme/widgets/pulls/{n}/reviews")))
            .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "message": message,
                "documentation_url": "https://docs.github.com/rest"
            })))
            .mount(&server)
            .await;
    }

    let mut db = Database::open_in_memory().expect("open db");
    seed_n(db.connection(), 2);
    let client = GitHubClient::new_for_reviews(&GithubConfig::default())
        .expect("client builds")
        .with_api_base(server.uri());
    let prs = select_review_candidates(db.connection(), false, 2).expect("select");
    let mut stats = CollectionStats::default();
    ingest_reviews(&mut db, &client, 1, &prs, &mut stats).await;

    assert!(
        stats.stage_failures().is_empty(),
        "a 403 must not fail the stage; got: {:?}",
        stats.errors
    );
    assert_eq!(
        stats.reviewer_faults,
        Some(ReviewerFaultCounts {
            failed_403: 2,
            failed_404: 0,
            failed_other: 0,
        })
    );
    let conn = db.connection();
    let held: Vec<i64> = failure_rows(conn).into_iter().map(|(n, _, _)| n).collect();
    assert_eq!(held, vec![1], "only the permission 403 is held back");
    assert_eq!(
        selected_at(conn, false, 1, chrono::Utc::now()),
        vec![2],
        "the rate-limited PR is retried next run"
    );
}

/// Why: #320 — a stale record would hold a fetchable PR out of the cap for up
/// to the horizon after the operator fixed access.
/// What: PR 1 answers 403, then is fetched. Asserts the record is gone and,
/// once GitHub reports a later `updated_at`, PR 1 is selected under a cap
/// inside the old horizon.
/// Test: this test itself.
#[test]
fn a_successful_fetch_clears_the_failure_record() {
    let mut db = Database::open_in_memory().expect("open db");
    let id = seed(db.connection(), 1, "2024-01-01T00:00:00+00:00");
    let mut stats = CollectionStats::default();
    let fail = vec![(id, "acme/widgets".to_string(), 1, failed(Some(403)))];
    record_review_outcomes(&mut db, fail, 1, FAILED_AT, Vec::new(), &mut stats);
    assert_eq!(failure_rows(db.connection()).len(), 1);

    let ok = vec![(
        id,
        "acme/widgets".to_string(),
        1,
        ReviewFetch::Fetched(Vec::new()),
    )];
    let mut stats = CollectionStats::default();
    record_review_outcomes(&mut db, ok, 1, FAILED_AT, Vec::new(), &mut stats);
    assert!(stats.errors.is_empty(), "{:?}", stats.errors);

    let conn = db.connection();
    assert!(failure_rows(conn).is_empty(), "the record is cleared");
    assert!(marker(conn, 1).is_some(), "the fetched PR is marked");
    conn.execute(
        "UPDATE pull_requests SET updated_at = '2024-05-01T00:00:00Z' WHERE id = ?1",
        params![id],
    )
    .expect("bump updated_at");
    assert_eq!(selected_at(conn, false, 1, after_failure(0, 1)), vec![1]);
}

/// Why: #320 Fail-Open Check — the record write must not fail silently: a
/// lost record means the PR keeps taking capped slots, which is the bug.
/// What: drops `pr_reviewer_fetch_failures`, then PR 2 answers 403 and PR 1
/// 404. Asserts one stage failure naming both PRs (so `tga collect` exits
/// non-zero), the 403 and 404 warnings still present, and counts 1 / 1 / 0.
/// Test: this test itself. Catches an error arm that drops or only logs the
/// write error.
#[test]
fn a_failed_record_write_fails_the_stage_and_keeps_the_counts() {
    let mut db = Database::open_in_memory().expect("open db");
    let ids = seed_n(db.connection(), 2);
    db.connection()
        .execute_batch("DROP TABLE pr_reviewer_fetch_failures;")
        .expect("drop table");
    let outcomes = vec![
        (ids[1], "acme/widgets".to_string(), 2, failed(Some(403))),
        (ids[0], "acme/widgets".to_string(), 1, failed(Some(404))),
    ];
    let mut stats = CollectionStats::default();
    record_review_outcomes(&mut db, outcomes, 2, FAILED_AT, Vec::new(), &mut stats);

    let failures = stats.stage_failures();
    assert_eq!(failures.len(), 1, "one stage failure: {:?}", stats.errors);
    let msg = &failures[0].message;
    for needle in [
        "could not record",
        "2 pull request(s)",
        "acme/widgets#2",
        "acme/widgets#1",
    ] {
        assert!(msg.contains(needle), "missing `{needle}` in: {msg}");
    }
    assert_eq!(stats.errors.len(), 3, "403 + 404 warnings + 1 failure");
    assert_eq!(
        stats.reviewer_faults,
        Some(ReviewerFaultCounts {
            failed_403: 1,
            failed_404: 1,
            failed_other: 0,
        })
    );
}
