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

use super::ingest_reviews;
use crate::collect::collector::CollectionStats;
use crate::collect::github::reviewer_store::select_review_candidates;
use crate::collect::github::GitHubClient;
use crate::core::config::GithubConfig;
use crate::core::db::Database;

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
