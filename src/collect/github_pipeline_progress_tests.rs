//! #334: the PR fetch and the reviewer pass log phase start, progress and end
//! lines over a multi-repo run.
//!
//! Why: on the 12-14 and 12-21 weeklies both phases ran silent for up to 84
//! minutes, so the slow step could not be named.
//! What: drives each phase against a local mock over three repositories with
//! `progress_log_every = 1` and asserts the start line, one progress line per
//! item naming its repository with done/total and elapsed time, and the end
//! line. The data assertions show the logging changed nothing stored.
//! Test: this module.

use std::sync::Arc;

use rusqlite::params;
use tokio::task::JoinSet;
use tracing::Instrument as _;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::ingest_reviews;
use crate::collect::collector::CollectionStats;
use crate::collect::github::GitHubClient;
use crate::collect::pr_provider::PrProvider;
use crate::core::config::GithubConfig;
use crate::core::db::Database;

const REPOS: [&str; 3] = ["acme/alpha", "acme/beta", "acme/gamma"];

/// Count captured lines that contain every needle.
fn count(lines: &[&str], needles: &[&str]) -> usize {
    lines
        .iter()
        .filter(|l| needles.iter().all(|n| l.contains(n)))
        .count()
}

/// Fail with every captured line when any `(needles, want)` count is off.
fn expect_counts(lines: &[&str], checks: &[(&[&str], usize)]) -> Result<(), String> {
    for (needles, want) in checks {
        let got = count(lines, needles);
        if got != *want {
            return Err(format!(
                "{needles:?}: want {want}, got {got}\n{}",
                lines.join("\n")
            ));
        }
    }
    Ok(())
}

/// Why: #334 criteria 1-3 for the PR enrichment phases.
/// What: three repositories, one pull request each, through the real drain.
/// Asserts `pr-fetch` and `github-pr-list` each log one start and one
/// `complete` end line, `github-pr-list` logs a progress line per repository
/// with `done=N total=3`, and all three pull requests are stored.
/// Test: this test itself.
#[tokio::test]
#[tracing_test::traced_test]
async fn the_pr_fetch_logs_start_progress_and_end_per_repo() {
    let server = MockServer::start().await;
    for (i, slug) in REPOS.iter().enumerate() {
        let body = serde_json::json!([{
            "number": i + 1, "title": "T", "user": { "login": "ada" },
            "state": "open", "created_at": "2026-01-01T00:00:00Z",
            "merged_at": null, "merge_commit_sha": null,
        }]);
        Mock::given(method("GET"))
            .and(path(format!("/repos/{slug}/pulls")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
    }
    let cfg = GithubConfig {
        fetch_prs: true,
        progress_log_every: 1,
        ..GithubConfig::default()
    };
    let repos = REPOS
        .iter()
        .filter_map(|s| s.split_once('/'))
        .map(|(o, r)| (o.to_string(), r.to_string()))
        .collect();
    let client = GitHubClient::new_for_prs(&cfg, repos)
        .expect("client builds")
        .with_api_base(server.uri());
    let provider: Arc<dyn PrProvider + Send + Sync> = Arc::new(client);
    let providers = vec![Arc::clone(&provider)];
    let mut set = JoinSet::new();
    // The span keeps the spawned fetch's lines in this test's capture.
    set.spawn(
        async move { ("github".to_string(), provider.fetch_pull_requests().await) }
            .in_current_span(),
    );
    let mut db = Database::open_in_memory().expect("open db");
    let mut stats = CollectionStats::default();
    crate::collect::pr_pipeline::drain_and_store_pull_requests(
        set, &providers, &mut db, &mut stats,
    )
    .await;

    assert_eq!(stats.prs_fetched, 3, "every pull request is still stored");
    assert!(stats.errors.is_empty(), "{:?}", stats.errors);
    logs_assert(|lines: &[&str]| {
        expect_counts(
            lines,
            &[
                (
                    &["collect phase started", "phase=\"pr-fetch\"", "total=1"],
                    1,
                ),
                (
                    &[
                        "collect phase started",
                        "phase=\"github-pr-list\"",
                        "total=3",
                    ],
                    1,
                ),
                (&["collect phase progress", "phase=\"github-pr-list\""], 3),
                (
                    &[
                        "phase=\"github-pr-list\"",
                        "repo=acme/alpha",
                        "done=1",
                        "total=3",
                        "elapsed_s=",
                    ],
                    1,
                ),
                (
                    &[
                        "phase=\"github-pr-list\"",
                        "repo=acme/beta",
                        "done=2",
                        "total=3",
                    ],
                    1,
                ),
                (
                    &[
                        "phase=\"github-pr-list\"",
                        "repo=acme/gamma",
                        "done=3",
                        "total=3",
                    ],
                    1,
                ),
                (
                    &[
                        "collect phase progress",
                        "phase=\"pr-fetch\"",
                        "repo=github",
                        "done=1",
                    ],
                    1,
                ),
                (
                    &[
                        "collect phase ended",
                        "phase=\"github-pr-list\"",
                        "outcome=\"complete\"",
                        "done=3",
                        "elapsed_s=",
                    ],
                    1,
                ),
                (
                    &[
                        "collect phase ended",
                        "phase=\"pr-fetch\"",
                        "outcome=\"complete\"",
                        "done=1",
                    ],
                    1,
                ),
            ],
        )
    });
}

/// Why: #334 criteria 1-3 for the reviewer pass.
/// What: three PRs in three repositories, each answering one review. Asserts
/// one start line with `total=3`, a progress line per PR naming its
/// repository with done/total, one `complete` end line, and three stored
/// reviewer rows.
/// Test: this test itself.
#[tokio::test]
#[tracing_test::traced_test]
async fn the_reviewer_pass_logs_start_progress_and_end() {
    let server = MockServer::start().await;
    let mut db = Database::open_in_memory().expect("open db");
    let mut prs = Vec::new();
    for (i, slug) in REPOS.iter().enumerate() {
        let n = i as u64 + 1;
        Mock::given(method("GET"))
            .and(path(format!("/repos/{slug}/pulls/{n}/reviews")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                    "id": n, "state": "APPROVED", "user": { "login": format!("rev{n}") },
                    "submitted_at": "2026-01-02T00:00:00Z",
                }])),
            )
            .mount(&server)
            .await;
        let conn = db.connection();
        conn.execute(
            "INSERT INTO pull_requests \
             (provider, repository, pr_number, title, author, state, created_at, commit_shas) \
             VALUES ('github', ?1, ?2, 'T', 'u', 'open', '2026-01-01T00:00:00Z', '[]')",
            params![slug, n as i64],
        )
        .expect("seed pr");
        prs.push((conn.last_insert_rowid(), slug.to_string(), n));
    }
    let client = GitHubClient::new_for_reviews(&GithubConfig::default())
        .expect("client builds")
        .with_progress_every(1)
        .with_api_base(server.uri());
    let mut stats = CollectionStats::default();
    ingest_reviews(&mut db, &client, 1, &prs, &mut stats).await;

    assert_eq!(
        stats.reviewers_fetched, 3,
        "every reviewer row is still stored"
    );
    logs_assert(|lines: &[&str]| {
        expect_counts(
            lines,
            &[
                (
                    &[
                        "collect phase started",
                        "phase=\"github-reviewers\"",
                        "total=3",
                    ],
                    1,
                ),
                (&["collect phase progress", "phase=\"github-reviewers\""], 3),
                (
                    &[
                        "phase=\"github-reviewers\"",
                        "repo=acme/alpha",
                        "done=1",
                        "total=3",
                        "elapsed_s=",
                    ],
                    1,
                ),
                (
                    &["phase=\"github-reviewers\"", "repo=acme/beta", "done=2"],
                    1,
                ),
                (
                    &["phase=\"github-reviewers\"", "repo=acme/gamma", "done=3"],
                    1,
                ),
                (
                    &[
                        "collect phase ended",
                        "phase=\"github-reviewers\"",
                        "outcome=\"complete\"",
                        "done=3",
                        "elapsed_s=",
                    ],
                    1,
                ),
            ],
        )
    });
}
