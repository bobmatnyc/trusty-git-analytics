//! #337: per-repository PR persistence and the incremental listing.
//!
//! Why: a weekly killed by its timeout mid-listing lost every PR row of the
//! run, and every run re-read every page of every repository.
//! What: drives the real GitHub client and the real streamed drain against a
//! local mock. Covers the abort (criterion 3), the watermark stop and its
//! full-listing override (criterion 2), and the rows-before-watermark
//! transaction.
//! Test: this module.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::{
    load_watermarks, next_watermark, reached_watermark, store_batch, walk_watermark, PrBatch,
};
use crate::collect::collector::CollectionStats;
use crate::collect::github::client::PAGE_SIZE;
use crate::collect::github::GitHubClient;
use crate::collect::pr_provider::PrProvider;
use crate::core::config::GithubConfig;
use crate::core::db::Database;
use crate::core::models::{PrState, PullRequest};

fn ts(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s)
        .expect("test timestamp")
        .with_timezone(&Utc)
}

/// `count` open pull requests numbered from `first`, in the list shape, all
/// last updated at `updated_at`.
fn pulls(first: usize, count: usize, updated_at: &str) -> serde_json::Value {
    (first..first + count)
        .map(|n| {
            serde_json::json!({
                "number": n, "title": "T", "user": { "login": "ada" },
                "state": "open", "created_at": "2026-01-01T00:00:00Z",
                "merged_at": null, "updated_at": updated_at,
            })
        })
        .collect()
}

fn client(server: &MockServer, slugs: &[&str]) -> Arc<dyn PrProvider + Send + Sync> {
    let cfg = GithubConfig {
        fetch_prs: true,
        ..GithubConfig::default()
    };
    let repos = slugs
        .iter()
        .filter_map(|s| s.split_once('/'))
        .map(|(o, r)| (o.to_string(), r.to_string()))
        .collect();
    let c = GitHubClient::new_for_prs(&cfg, repos)
        .expect("client builds")
        .with_api_base(server.uri());
    Arc::new(c)
}

/// The collector's PR step for one provider: the same spawn and streamed
/// drain `fetch_and_store_prs` runs.
async fn collect_prs(
    provider: Arc<dyn PrProvider + Send + Sync>,
    db: &mut Database,
    full: bool,
) -> CollectionStats {
    let providers = vec![provider];
    let (set, batches) = crate::collect::pr_pipeline::spawn_listings(&providers, db, full);
    let mut stats = CollectionStats::default();
    crate::collect::pr_pipeline::drain_streamed_pull_requests(
        set, batches, &providers, db, &mut stats,
    )
    .await;
    stats
}

fn pr_count(db: &Database, repository: &str) -> i64 {
    db.connection()
        .query_row(
            "SELECT COUNT(*) FROM pull_requests WHERE repository = ?1",
            [repository],
            |r| r.get(0),
        )
        .expect("count PRs")
}

/// Why: #337 criterion 3 — the 120-minute timeout killed collect mid-listing
/// and every PR row of the run was lost, because nothing was stored until the
/// whole listing ended.
/// What: four repositories; the third never answers within the run. The
/// collect is aborted (its future dropped, which aborts the listing task)
/// after repository 2 of 4. The database file is then reopened: repositories
/// 1 and 2 have their rows and a watermark, 3 and 4 have neither.
/// Test: this test itself. Catches "store only at the end" and "watermark
/// written without its rows".
#[tokio::test]
async fn an_aborted_collect_keeps_every_repo_listed_before_the_abort() {
    let server = MockServer::start().await;
    let slugs = ["acme/one", "acme/two", "acme/three", "acme/four"];
    for (i, slug) in slugs.iter().enumerate() {
        let mut reply =
            ResponseTemplate::new(200).set_body_json(pulls(i * 10 + 1, 3, "2026-03-01T00:00:00Z"));
        if *slug == "acme/three" {
            reply = reply.set_delay(Duration::from_secs(600));
        }
        Mock::given(method("GET"))
            .and(path(format!("/repos/{slug}/pulls")))
            .respond_with(reply)
            .mount(&server)
            .await;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("tga.db");
    {
        let mut db = Database::open(&db_path).expect("open db");
        let provider = client(&server, &slugs);
        let run = collect_prs(provider, &mut db, false);
        let aborted = tokio::time::timeout(Duration::from_secs(3), run).await;
        assert!(aborted.is_err(), "the run must still be listing repo 3");
    }

    let db = Database::open(&db_path).expect("reopen db");
    assert_eq!(pr_count(&db, "acme/one"), 3, "repo 1 of 4 is stored");
    assert_eq!(pr_count(&db, "acme/two"), 3, "repo 2 of 4 is stored");
    assert_eq!(pr_count(&db, "acme/three"), 0);
    assert_eq!(pr_count(&db, "acme/four"), 0);
    let marks = load_watermarks(&db, "github").expect("load watermarks");
    let mut listed: Vec<&str> = marks.keys().map(String::as_str).collect();
    listed.sort_unstable();
    assert_eq!(listed, ["acme/one", "acme/two"]);
    assert_eq!(marks["acme/one"], ts("2026-03-01T00:00:00Z"));
}

/// Mount a two-page repository: page 1 is a full page updated on 03-01 whose
/// last row was updated on 01-15, page 2 one row updated on 01-10.
async fn two_page_repo(server: &MockServer) {
    let mut page1 = pulls(1, PAGE_SIZE as usize, "2026-03-01T00:00:00Z");
    page1[PAGE_SIZE as usize - 1]["updated_at"] = "2026-01-15T00:00:00Z".into();
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls"))
        .and(query_param("sort", "updated"))
        .and(query_param("direction", "desc"))
        .and(query_param("page", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(page1))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(pulls(
            500,
            1,
            "2026-01-10T00:00:00Z",
        )))
        .mount(server)
        .await;
}

async fn pages_fetched(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .map(|r| r.len())
        .unwrap_or_default()
}

/// Why: #337 criterion 2 — a weekly with no new PRs re-read every page of
/// every repository. With a watermark the walk must stop at the first page
/// that reaches it, and `--full-pr-list` must still read everything.
/// What: a two-page repository. The first run (no watermark) reads both pages
/// and stores the newest `updated_at` as the watermark. The second run stops
/// after page 1, whose last row is older than the watermark. A third run with
/// `full` reads both pages again.
/// Test: this test itself. Catches "no early stop", "stop before the
/// watermark" and "the full listing is gone".
#[tokio::test]
async fn an_incremental_walk_stops_at_the_watermark_page() {
    let server = MockServer::start().await;
    two_page_repo(&server).await;
    let mut db = Database::open_in_memory().expect("open db");
    let slugs = ["acme/widgets"];

    let first = collect_prs(client(&server, &slugs), &mut db, false).await;
    assert!(first.errors.is_empty(), "{:?}", first.errors);
    assert_eq!(first.prs_fetched, PAGE_SIZE as usize + 1);
    assert_eq!(pages_fetched(&server).await, 2, "no watermark: full walk");
    let marks = load_watermarks(&db, "github").expect("load");
    assert_eq!(marks["acme/widgets"], ts("2026-03-01T00:00:00Z"));

    server.reset().await;
    two_page_repo(&server).await;
    let second = collect_prs(client(&server, &slugs), &mut db, false).await;
    assert!(second.errors.is_empty(), "{:?}", second.errors);
    assert_eq!(pages_fetched(&server).await, 1, "the walk stops at page 1");
    assert_eq!(pr_count(&db, "acme/widgets"), PAGE_SIZE as i64 + 1);

    server.reset().await;
    two_page_repo(&server).await;
    let full = collect_prs(client(&server, &slugs), &mut db, true).await;
    assert!(full.errors.is_empty(), "{:?}", full.errors);
    assert_eq!(pages_fetched(&server).await, 2, "--full-pr-list reads all");
}

/// Why: a page-2 failure leaves a short listing; storing a watermark for it
/// would make the next incremental run skip the PRs page 2 never returned.
/// What: page 1 is full, page 2 answers 404. Page 1's rows are stored and no
/// watermark is written.
/// Test: this test itself.
#[tokio::test]
async fn a_walk_that_stopped_on_an_error_keeps_its_rows_but_not_a_watermark() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls"))
        .and(query_param("page", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(pulls(
            1,
            PAGE_SIZE as usize,
            "2026-03-01T00:00:00Z",
        )))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let mut db = Database::open_in_memory().expect("open db");

    let stats = collect_prs(client(&server, &["acme/widgets"]), &mut db, false).await;

    assert_eq!(stats.prs_fetched, PAGE_SIZE as usize);
    assert_eq!(pr_count(&db, "acme/widgets"), PAGE_SIZE as i64);
    assert!(
        load_watermarks(&db, "github").expect("load").is_empty(),
        "a short listing must not advance the watermark"
    );
}

fn pr(n: u64, updated_at: Option<&str>) -> PullRequest {
    PullRequest {
        id: 0,
        pr_number: n,
        repository: "acme/widgets".into(),
        title: "T".into(),
        author: "ada".into(),
        state: PrState::Open,
        created_at: ts("2026-01-01T00:00:00Z"),
        merged_at: None,
        commit_shas: "[]".into(),
        fetched_at: "2026-04-01T00:00:00Z".into(),
        head_ref: None,
        body_ticket_id: None,
        updated_at: updated_at.map(ts),
    }
}

/// Why: #337 criterion 2 — the watermark is stored only once its rows
/// commit; a failed store must leave neither.
/// What: a batch with a watermark stores both; a batch whose watermark write
/// fails (table dropped) rolls its rows back too.
/// Test: this test itself.
#[test]
fn a_batch_and_its_watermark_commit_together() {
    let server_uri = "http://127.0.0.1:9";
    let cfg = GithubConfig::default();
    let gh = GitHubClient::new_for_prs(&cfg, vec![("acme".into(), "widgets".into())])
        .expect("client builds")
        .with_api_base(server_uri);
    let db = Database::open_in_memory().expect("open db");
    let batch = |n: u64| PrBatch {
        provider: "github".into(),
        repository: "acme/widgets".into(),
        prs: vec![pr(n, Some("2026-03-01T00:00:00Z"))],
        watermark: Some(ts("2026-03-01T00:00:00Z")),
    };

    assert_eq!(store_batch(&db, &gh, &batch(1)).expect("store"), 1);
    assert_eq!(pr_count(&db, "acme/widgets"), 1);
    assert_eq!(load_watermarks(&db, "github").expect("load").len(), 1);

    db.connection()
        .execute_batch("DROP TABLE pr_list_watermarks")
        .expect("drop");
    assert!(store_batch(&db, &gh, &batch(2)).is_err());
    assert_eq!(pr_count(&db, "acme/widgets"), 1, "PR 2 rolled back");
}

/// Why: the stop and advance rules decide which PRs a run never reads.
/// What: a row strictly older than the watermark stops the walk; one at the
/// watermark or with no `updated_at` does not. The next watermark is the
/// newest `updated_at`, never earlier than the previous one.
/// Test: this test itself.
#[test]
fn the_watermark_stops_on_older_rows_and_never_moves_back() {
    let wm = ts("2026-02-01T00:00:00Z");
    assert!(reached_watermark(
        &[
            pr(1, Some("2026-03-01T00:00:00Z")),
            pr(2, Some("2026-01-31T23:59:59Z"))
        ],
        wm
    ));
    assert!(!reached_watermark(
        &[pr(1, Some("2026-02-01T00:00:00Z")), pr(2, None)],
        wm
    ));

    let rows = [
        pr(1, Some("2026-01-05T00:00:00Z")),
        pr(2, Some("2026-01-09T00:00:00Z")),
    ];
    assert_eq!(
        next_watermark(&rows, None),
        Some(ts("2026-01-09T00:00:00Z"))
    );
    assert_eq!(next_watermark(&rows, Some(wm)), Some(wm));
    assert_eq!(next_watermark(&[], None), None);
}

/// Why: #337 fix round — the advance rule decides whether a short listing
/// moves the watermark past PRs it never returned.
/// What: with a stored watermark, a walk that was `stopped` (error or rate
/// limit) or `capped` yields `None` (keep the old one); a clean walk yields
/// the newest `updated_at`.
/// Test: this test itself.
#[test]
fn a_stopped_or_capped_walk_never_advances_the_watermark() {
    let since = Some(ts("2026-02-01T00:00:00Z"));
    let rows = [pr(1, Some("2026-03-01T00:00:00Z"))];
    assert_eq!(walk_watermark(&rows, since, true, false), None, "stopped");
    assert_eq!(walk_watermark(&rows, since, false, true), None, "capped");
    assert_eq!(walk_watermark(&rows, since, true, true), None);
    assert_eq!(
        walk_watermark(&rows, since, false, false),
        Some(ts("2026-03-01T00:00:00Z")),
        "clean"
    );
}

const OLD_MARK: &str = "2026-02-01T00:00:00Z";

/// Store `OLD_MARK` as `acme/widgets`'s watermark, as an earlier run would.
fn seed_old_watermark(db: &Database) {
    db.connection()
        .execute(
            "INSERT INTO pr_list_watermarks (provider, repository, listed_through, listed_at) \
             VALUES ('github', 'acme/widgets', ?1, ?1)",
            [OLD_MARK],
        )
        .expect("seed watermark");
}

/// Run the collector's PR step over `acme/widgets` with `gh`.
async fn collect_with(gh: GitHubClient, db: &mut Database) -> CollectionStats {
    collect_prs(Arc::new(gh), db, false).await
}

fn gh_at(server: &MockServer) -> GitHubClient {
    let cfg = GithubConfig {
        fetch_prs: true,
        ..GithubConfig::default()
    };
    GitHubClient::new_for_prs(&cfg, vec![("acme".into(), "widgets".into())])
        .expect("client builds")
        .with_api_base(server.uri())
}

/// Why: #337 fix round — a rate limit on page 2 of an incremental walk left
/// no test proving the OLD watermark survives; advancing it would skip every
/// PR past page 1 on the next run.
/// What: stored watermark 02-01; page 1 is a full page updated 03-01 (newer,
/// so the walk continues); page 2 answers 403 with `Retry-After` over a 1 s
/// run budget (Throttled). Page 1's rows are stored and the watermark is
/// still 02-01.
/// Test: this test itself; fails when Throttled counts as a clean walk.
#[tokio::test]
async fn a_rate_limited_incremental_walk_keeps_the_old_watermark() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls"))
        .and(query_param("page", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(pulls(
            1,
            PAGE_SIZE as usize,
            "2026-03-01T00:00:00Z",
        )))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(403).insert_header("retry-after", "30"))
        .mount(&server)
        .await;
    let mut db = Database::open_in_memory().expect("open db");
    seed_old_watermark(&db);
    let budget =
        crate::collect::github::budget::RunBudget::with_sleep_budget(Duration::from_secs(1));

    collect_with(gh_at(&server).with_run_budget(&budget), &mut db).await;

    assert_eq!(
        pr_count(&db, "acme/widgets"),
        PAGE_SIZE as i64,
        "page 1 kept"
    );
    let marks = load_watermarks(&db, "github").expect("load");
    assert_eq!(marks["acme/widgets"], ts(OLD_MARK), "watermark unchanged");
}

/// Why: #337 fix round — no test stopped a walk at the page cap, so dropping
/// the cap from the advance rule went unnoticed.
/// What: stored watermark 02-01; every page is a full page updated 03-01, and
/// the client's pulls cap is 2. The walk reads two pages, stores the rows and
/// leaves the watermark at 02-01.
/// Test: this test itself; fails when a capped walk counts as clean.
#[tokio::test]
async fn a_capped_incremental_walk_keeps_the_old_watermark() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(pulls(
            1,
            PAGE_SIZE as usize,
            "2026-03-01T00:00:00Z",
        )))
        .mount(&server)
        .await;
    let mut db = Database::open_in_memory().expect("open db");
    seed_old_watermark(&db);

    collect_with(gh_at(&server).with_pulls_page_cap(2), &mut db).await;

    assert_eq!(pages_fetched(&server).await, 2, "the cap ends the walk");
    assert_eq!(pr_count(&db, "acme/widgets"), PAGE_SIZE as i64);
    let marks = load_watermarks(&db, "github").expect("load");
    assert_eq!(marks["acme/widgets"], ts(OLD_MARK), "watermark unchanged");
}
