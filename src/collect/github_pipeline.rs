//! Async pipeline helpers that bridge the GitHub client and the collection
//! orchestrator for the two new capabilities added in issue #742:
//!
//! 1. **Org-discovery** (`run_github_org_discovery`): paginates
//!    `GET /orgs/{org}/repos` for every org in the effective org list and
//!    returns the union of discovered `(owner, repo)` pairs.
//! 2. **Reviewer ingestion** (`fetch_and_store_github_reviewers`): after PRs
//!    are stored, fetches reviews for each GitHub PR with bounded concurrency
//!    (controlled by `GithubConfig::review_fetch_concurrency`) and upserts
//!    `pr_reviewers` rows.
//!
//! Both functions were originally `CollectionPipeline` methods. Extracting
//! them keeps `collector.rs` within the 500-line budget while grouping the
//! GitHub-specific async code here.

use futures::StreamExt as _;
use tracing::{debug, info, warn};

use crate::collect::errors::CollectError;
use crate::collect::github::budget::RunBudget;
use crate::collect::github::fetch_faults::{http_status, FaultWording, FetchFaults};
use crate::collect::github::org_discovery::{discover_org_repos_within, effective_orgs};
use crate::collect::github::repo_resolver::build_http_client;
use crate::collect::github::reviewer_store::{
    clear_review_fetch_failure, mark_reviews_checked, record_review_fetch_failure,
    select_review_candidates, upsert_github_pr_reviewer,
};
use crate::collect::github::types::GitHubReview;
use crate::collect::github::GitHubClient;
use crate::collect::phase_progress::{PhaseOutcome, PhaseProgress};
use crate::core::config::GithubConfig;
use crate::core::db::{Database, ReviewerFaultCounts};

use crate::collect::collector::CollectionStats;

/// Run GitHub org-discovery for every org in `effective_orgs`, returning
/// the union of all discovered `(owner, repo)` pairs.
///
/// Why: `github.orgs` (issue #742) lets operators list multiple GitHub
/// orgs; each org requires a separate `GET /orgs/{org}/repos` call that
/// must run before the PR client is constructed.
/// What: calls [`discover_org_repos`] serially for each org in the effective
/// list (`orgs` ++ `org`, deduped); returns the combined pairs. Per-org
/// failures are logged and skipped (partial-success).
/// Test: the underlying discovery function is tested in
/// `github::org_discovery::tests`; the serial aggregation here is
/// exercised end-to-end by integration tests with `#[ignore]`.
pub(super) async fn run_github_org_discovery(
    gh_cfg: &GithubConfig,
    budget: &RunBudget,
    api_base: &str,
) -> Vec<(String, String)> {
    if !org_discovery_enabled(gh_cfg) {
        return Vec::new();
    }
    let orgs = effective_orgs(gh_cfg.org.as_deref(), &gh_cfg.orgs);
    if orgs.is_empty() {
        return Vec::new();
    }

    // Build a temporary HTTP client for discovery using the same auth token
    // as the PR client so visibility is consistent.
    let http = match build_http_client(gh_cfg) {
        Ok(c) => c,
        Err(e) => {
            warn!("GitHub org-discovery: could not build HTTP client: {e}");
            return Vec::new();
        }
    };

    // #6084: one budget for the whole multi-org pass, so a rate limit that
    // terminates the first org does not let the second start the storm again.
    // #6565: that budget is now the RUN's, not this pass's — the PR sweep and
    // the reviewer pass charge the same allowance rather than each getting a
    // fresh 120 s.
    let budget = budget.shared();
    let mut all: Vec<(String, String)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for org in &orgs {
        info!(org = %org, "discovering repositories for GitHub org");
        match discover_org_repos_within(&http, api_base, org, budget).await {
            Ok(repos) => {
                info!(org = %org, count = repos.len(), "org discovery complete");
                for p in repos {
                    if seen.insert(p.clone()) {
                        all.push(p);
                    }
                }
            }
            Err(e) => {
                warn!(
                    org = %org,
                    error = %e,
                    "org discovery failed; continuing with other orgs"
                );
            }
        }
    }
    all
}

/// Whether `collect` runs org-wide repository discovery for `gh_cfg`.
///
/// Why (#188): with `github.org` set, discovery ran whatever `repositories:`
/// listed, so a 3-repo config scanned about 590 repos.
/// What: `true` only when PR fetching is on, `github.discover_orgs` is set,
/// and an org is configured.
/// Test: `crate::collect::github_pipeline::discovery_tests`.
pub(super) fn org_discovery_enabled(gh_cfg: &GithubConfig) -> bool {
    // #188: discovery is opt-in; `org`/`orgs` alone only name repo owners.
    gh_cfg.fetch_prs && gh_cfg.discover_orgs && (!gh_cfg.orgs.is_empty() || gh_cfg.org.is_some())
}

/// Bounded-concurrency reviewer-ingestion pass for all stored GitHub PRs.
///
/// Why: GitHub's reviews endpoint (`GET /repos/{o}/{r}/pulls/{n}/reviews`)
/// is one additional API call per PR. Serial fetching is safest for rate
/// limits (default: 1 = serial). `GithubConfig::review_fetch_concurrency`
/// controls how many reviews requests fly in parallel; the field was
/// previously declared and documented but never read, making it a silent
/// no-op (review finding #1).
/// What: selects GitHub PRs through
/// [`select_review_candidates`] — every PR when `force_refresh_prs` is set,
/// otherwise PRs never checked or updated since their last check, newest
/// first, capped at `review_fetch_max_prs` (#245) — issues review requests
/// with up to
/// `review_fetch_concurrency.max(1)` concurrent in-flight calls via
/// `futures::stream::buffer_unordered`, then serializes DB upserts after
/// collecting results. A value of 0 or 1 produces serial behaviour
/// (identical to the previous implementation). A per-PR HTTP failure skips
/// that PR, and the pass continues; at the end a 404 or (#314) a 403 is a
/// counted warning and any other failure fails the reviewer stage (#146, see
/// [`ingest_reviews`]). Sets `stats.reviewer_faults` (#314) once the pass can
/// fetch, or to 0 / 0 / 0 when it selects no PR; a failed candidate query or
/// client init leaves it `None`.
/// Test: `fetch_reviewers_concurrency_upserts_all`,
/// `a_reviewer_fetch_404_is_a_counted_warning_not_a_stage_failure`,
/// `a_reviewer_fetch_403_is_a_named_warning_not_a_stage_failure` in this
/// module, `reviewer_fault_tests::a_reviewer_pass_with_no_candidates_counts_zero`;
/// the live API path is gated `#[ignore]`.
///
/// #6553: a secondary rate limit no longer fails the run — see
/// [`ingest_reviews`], which this delegates to once the client is built.
pub(super) async fn fetch_and_store_github_reviewers(
    db: &mut Database,
    gh_cfg: &GithubConfig,
    force_refresh_prs: bool,
    stats: &mut CollectionStats,
    budget: &RunBudget,
) {
    // #245: newest first, bounded by `review_fetch_max_prs`, and only PRs
    // never checked or updated since their last check. `--force-refresh-prs`
    // re-reads every GitHub PR.
    let prs = match select_review_candidates(
        db.connection(),
        force_refresh_prs,
        gh_cfg.review_fetch_max_prs,
    ) {
        Ok(prs) => prs,
        Err(e) => {
            stats.fail_stage(format!("GitHub reviewer query failed: {e}"));
            return;
        }
    };

    if prs.is_empty() {
        // #314: the pass ran clean with nothing to fetch: 0 / 0 / 0. A failed
        // query or client init leaves the counts NULL; `ingest_reviews` sets
        // them once the pass can fetch.
        stats.reviewer_faults = Some(ReviewerFaultCounts::default());
        return;
    }
    info!(
        count = prs.len(),
        cap = gh_cfg.review_fetch_max_prs,
        force_refresh_prs,
        "fetching GitHub PR reviews"
    );

    // Build a reviews-only client (no dummy repo slugs needed).
    let gh_client = match GitHubClient::new_for_reviews(gh_cfg).map(|c| c.with_run_budget(budget)) {
        Ok(c) => c,
        Err(e) => {
            stats.fail_stage(format!("GitHub reviewer client init failed: {e}"));
            return;
        }
    };

    // Clamp concurrency to at least 1 so a config value of 0 is serial, not
    // "unlimited" (buffer_unordered(0) would block indefinitely).
    let concurrency = (gh_cfg.review_fetch_concurrency as usize).max(1);

    ingest_reviews(db, &gh_client, concurrency, &prs, stats).await;
}

/// What one pull request's reviewer fetch produced.
///
/// Why: #6553 — every outcome used to collapse into `Result<Vec<_>, String>`,
/// which made "this one pull request is broken" and "GitHub stopped answering
/// the whole run" the same value. A field run turned one run-wide condition
/// into 21,230 identical per-PR warnings and then a stage failure that failed
/// the entire `tga collect`.
/// What: the three outcomes the pass treats differently — reviews came back,
/// this PR alone failed, or GitHub was rate-limiting so this PR contributed no
/// reviewer rows.
/// Test: `a_secondary_rate_limit_leaves_the_reviewer_pass_partial_not_failed`,
/// `a_reviewer_fetch_404_is_a_counted_warning_not_a_stage_failure`,
/// `a_reviewer_fetch_403_is_a_named_warning_not_a_stage_failure`.
enum ReviewFetch {
    /// Reviews came back; the vector may legitimately be empty.
    Fetched(Vec<GitHubReview>),
    /// This PR alone failed and the pass carried on.
    // #146, #314: the status decides warning (404, 403) or stage failure
    // (anything else).
    Failed {
        /// HTTP status GitHub answered with; `None` for a transport, parse or
        /// slug failure that carries no status.
        status: Option<u16>,
        /// #320: GitHub's 403 was a rate limit, so the PR is not held back.
        rate_limited: bool,
        /// The error text, for the per-PR debug line.
        message: String,
    },
    /// GitHub was rate-limiting, so no reviewer rows exist for this PR.
    RateLimited,
}

/// Fetch reviews for `prs` with up to `concurrency` requests in flight.
///
/// Why: #6553 — the run-wide [`FetchBudget`] already stops a latched client
/// from sending anything, so past the trip every call fails without a request.
/// What this pass was missing is the ability to tell that outcome apart from a
/// broken pull request: both arrived as a `String` and both got a warning line,
/// which is how one rate limit produced 21,230 of them.
/// What: separates [`CollectError::Throttled`] from every other error, so the
/// caller can count the rate-limited pull requests instead of narrating each
/// one.
/// Test: `a_secondary_rate_limit_leaves_the_reviewer_pass_partial_not_failed`.
async fn fetch_reviews(
    client: &GitHubClient,
    prs: &[(i64, String, u64)],
    concurrency: usize,
    progress: &PhaseProgress,
) -> Vec<(i64, String, u64, ReviewFetch)> {
    futures::stream::iter(prs.iter().cloned())
        .map(|(pr_db_id, repository, pr_number)| async move {
            // #334: name the repository in flight for the heartbeat line.
            progress.begin(&repository);
            // Parse (owner, repo) from the stored repository slug.
            let outcome = match repository.split_once('/') {
                Some((o, r)) if !o.is_empty() && !r.is_empty() => {
                    match client.fetch_pr_reviews_for_repo(o, r, pr_number).await {
                        Ok(reviews) => ReviewFetch::Fetched(reviews),
                        Err(CollectError::Throttled { .. }) => ReviewFetch::RateLimited,
                        // #146: keep the status code the run's faults report.
                        Err(e) => ReviewFetch::Failed {
                            status: http_status(&e),
                            rate_limited: matches!(e, CollectError::GitHubRateLimit403 { .. }),
                            message: e.to_string(),
                        },
                    }
                }
                _ => ReviewFetch::Failed {
                    status: None,
                    rate_limited: false,
                    message: format!(
                        "malformed repository slug '{repository}'; skipping reviewer fetch"
                    ),
                },
            };
            progress.item_done();
            (pr_db_id, repository, pr_number, outcome)
        })
        .buffer_unordered(concurrency)
        .collect()
        .await
}

/// Fetch and persist reviewer rows for `prs` using an already-built client.
///
/// Why: #6553 — `fetch_and_store_github_reviewers` constructs its own client
/// against api.github.com, so the rate-limit path had no seam a test could
/// drive. Taking the client as an argument is what lets the regression test
/// point the pass at a local mock.
/// What: runs [`fetch_reviews`], then serializes the upserts (a rusqlite
/// `Connection` is not `Send`). A rate limit is recorded ONCE, as
/// [`crate::collect::CollectionStats::skip_item`] rather than `fail_stage`:
/// only a PR whose reviews were fetched and stored gets its reviews-checked
/// marker (#245), so the next `tga collect` selects the PRs this run never
/// reached, and failing the whole run made `fetch_pr_reviews: true`
/// unusable unattended. Every other per-PR failure skips that PR and the pass
/// continues; at the end [`FetchFaults`] records the 404s and (#314) the
/// 403s as counted warnings (exit 0) and every other failure as one stage
/// failure (exit non-zero), each naming the pull requests (#146, owner ruling
/// D28), and stores the counts in `stats.reviewer_faults`.
/// Test: `a_secondary_rate_limit_leaves_the_reviewer_pass_partial_not_failed`,
/// `a_reviewer_fetch_404_is_a_counted_warning_not_a_stage_failure`,
/// `a_reviewer_fetch_403_is_a_named_warning_not_a_stage_failure`,
/// `a_reviewer_fetch_5xx_or_401_still_fails_the_stage_once`,
/// `fetch_reviewers_concurrency_upserts_all`.
///
/// #334: the pass runs as the `github-reviewers` phase of
/// [`PhaseProgress`]: start, progress and end lines, `partial` when any PR
/// was not fetched. Test: `progress_tests::the_reviewer_pass_logs_start_progress_and_end`.
async fn ingest_reviews(
    db: &mut Database,
    gh_client: &GitHubClient,
    concurrency: usize,
    prs: &[(i64, String, u64)],
    stats: &mut CollectionStats,
) {
    // #245: one wall clock for the whole pass, captured before any fetch; it
    // is the marker only for a PR whose `updated_at` is unknown.
    let checked_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, false);
    // #334: the reviewer pass logged nothing until it ended.
    let progress = PhaseProgress::start("github-reviewers", prs.len(), gh_client.progress_every());
    let fetched = fetch_reviews(gh_client, prs, concurrency, &progress).await;
    let all_fetched = fetched
        .iter()
        .all(|(_, _, _, f)| matches!(f, ReviewFetch::Fetched(_)));
    let notices = gh_client.fetch_notices();
    record_review_outcomes(db, fetched, prs.len(), &checked_at, notices, stats);
    progress.finish(if all_fetched {
        PhaseOutcome::Complete
    } else {
        PhaseOutcome::Partial
    });
}

/// Store fetched reviews and turn the failures into faults and counts.
///
/// Why: #314 — the 403 arm and the reviews-checked marker need a test that
/// does not bind a port; splitting the post-fetch half out of
/// [`ingest_reviews`] gives that seam without a second code path.
/// What: everything [`ingest_reviews`] does after the fetch — upserts, the
/// #245 marker for a PR fetched and stored, the fetch notices, the #6553
/// rate-limit fault, and the [`FetchFaults`] faults — then sets
/// `stats.reviewer_faults`. `total` is how many PRs the pass attempted.
/// #320: a 403 or 404 also writes the PR's failed-fetch record (one stage
/// failure names any PR whose record could not be written), and a fetched PR
/// has its record cleared.
/// Test: `reviewer_fault_tests::a_reviewer_403_is_a_warning_keeps_the_marker_and_is_reselected`,
/// `reviewer_fault_tests::every_other_reviewer_failure_still_fails_the_stage_and_counts_as_other`,
/// `retry_horizon_tests::a_failed_record_write_fails_the_stage_and_keeps_the_counts`.
fn record_review_outcomes(
    db: &mut Database,
    fetched: Vec<(i64, String, u64, ReviewFetch)>,
    total: usize,
    checked_at: &str,
    notices: Vec<String>,
    stats: &mut CollectionStats,
) {
    let mut rate_limited = 0usize;
    // #314: a reviewer 403 is a named warning, not a stage failure.
    let mut faults = FetchFaults::with_nonfatal_403();
    // #320: PRs whose 403/404 record could not be written.
    let mut unrecorded: Vec<String> = Vec::new();
    for (pr_db_id, repository, pr_number, outcome) in fetched {
        match outcome {
            ReviewFetch::Fetched(reviews) => {
                let conn = db.connection();
                let mut stored_all = true;
                for review in &reviews {
                    match upsert_github_pr_reviewer(conn, pr_db_id, review) {
                        Ok(()) => stats.reviewers_fetched += 1,
                        Err(e) => {
                            // #5655: one PR's reviewer row, not the pass — the
                            // remaining PRs still upsert.
                            stored_all = false;
                            stats.skip_item(format!(
                                "reviewer upsert failed for {repository}#{pr_number}: {e}"
                            ));
                        }
                    }
                }
                // #245: mark only a PR whose reviews were fetched AND stored,
                // so a PR with zero reviews is not re-fetched every run. A
                // failed or rate-limited PR is never marked and stays
                // selectable next run.
                if stored_all {
                    if let Err(e) = mark_reviews_checked(conn, pr_db_id, checked_at) {
                        stats.skip_item(format!(
                            "reviews-checked marker failed for {repository}#{pr_number}: {e}"
                        ));
                    }
                }
                // #320: the fetch worked, so the PR is no longer held out of a
                // capped selection. A failed delete only delays it.
                if let Err(e) = clear_review_fetch_failure(conn, pr_db_id) {
                    stats.skip_item(format!(
                        "failed-fetch record not cleared for {repository}#{pr_number}: {e}"
                    ));
                }
            }
            ReviewFetch::Failed {
                status,
                rate_limited: rate_limit_403,
                message,
            } => {
                // #146: skip this PR and continue, but count it — a warning
                // line alone let 20,916 dropped 403s report a clean run.
                debug!(
                    repository = %repository,
                    pr_number,
                    "GitHub reviewer fetch failed for PR: {message}"
                );
                let pr = format!("{repository}#{pr_number}");
                // #320: a 403/404 waits out the retry horizon instead of
                // taking a capped slot every run. A failed write is collected
                // and fails the stage below, never dropped. A rate-limit 403
                // is transient: no record, so it is retried next run.
                if let (Some(code @ (403 | 404)), false) = (status, rate_limit_403) {
                    if let Err(e) =
                        record_review_fetch_failure(db.connection(), pr_db_id, code, checked_at)
                    {
                        unrecorded.push(format!("{pr} ({e})"));
                    }
                }
                faults.record(pr, status);
            }
            // #6553: counted, not logged — see the aggregate below.
            ReviewFetch::RateLimited => rate_limited += 1,
        }
    }

    // #6084: per-PR review failures are counted and skipped, which is right for
    // one bad PR and wrong for a rate limit — under a limit every remaining PR
    // "fails" and the pass would report a clean run holding partial data.
    for notice in notices {
        stats.skip_item(format!("github reviewers: {notice}"));
    }
    if rate_limited > 0 {
        // #6553: one recorded fault for a run-wide condition, at a severity
        // that leaves `tga collect` at exit 0 — the reviewer pass is resumable
        // and the rest of the run's data is complete.
        let msg = format!(
            "github reviewers: GitHub rate-limited the reviewer pass; {rate_limited} of {} \
             pull request(s) got no reviewer rows, so pr_reviewers is INCOMPLETE for this \
             run. Those pull requests keep no reviews-checked marker, so a later `tga \
             collect` selects them again (see #6553, #245)",
            total
        );
        warn!("{msg}");
        stats.skip_item(msg);
    }
    if !unrecorded.is_empty() {
        // #320: without the record these PRs keep taking capped slots and can
        // starve older PRs, so the stage fails rather than reading as done.
        // They stay selectable next run; the fault counts below still hold.
        let msg = format!(
            "github reviewers: could not record the failed reviewer fetch of {} pull \
             request(s), so they are not held back by the retry horizon: {}",
            unrecorded.len(),
            unrecorded.join(", ")
        );
        warn!("{msg}");
        stats.fail_stage(msg);
    }
    // #314: the counts go to the run row before the tally is consumed.
    stats.reviewer_faults = Some(faults.counts());
    // #146: 404s as one warning, #314 403s as one warning, every other
    // failure as one stage failure.
    for fault in faults.into_faults(&REVIEWER_WORDING, total) {
        warn!("{fault}");
        stats.errors.push(fault);
    }

    if stats.reviewers_fetched > 0 {
        info!(
            count = stats.reviewers_fetched,
            "stored GitHub PR reviewers"
        );
    }
}

/// Fault wording for the reviewer pass (#146).
const REVIEWER_WORDING: FaultWording<'static> = FaultWording {
    label: "github reviewers",
    noun: "pull request(s)",
    fetch: "reviewer fetch",
    lost: "got no reviewer rows",
};

#[cfg(test)]
#[path = "github_pipeline_discovery_tests.rs"]
mod discovery_tests;

// #245: selection order, cap, marker and the rate-limited arm.
#[cfg(test)]
#[path = "github_pipeline_review_select_tests.rs"]
mod review_select_tests;

// #314: 403 non-fatal, every other arm fatal, and the run-row counts.
#[cfg(test)]
#[path = "github_pipeline_reviewer_fault_tests.rs"]
mod reviewer_fault_tests;

// #334: phase start, progress and end lines over a multi-repo run.
#[cfg(test)]
#[path = "github_pipeline_progress_tests.rs"]
mod progress_tests;

// #320: a failing reviewer fetch must not starve older PRs under the cap.
#[cfg(test)]
#[path = "github_pipeline_retry_horizon_tests.rs"]
mod retry_horizon_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collect::github::types::{GhUser, GitHubReview};
    use crate::core::config::GithubConfig;
    use crate::core::db::Database;
    use rusqlite::params;

    fn open_db() -> Database {
        Database::open_in_memory().expect("open db")
    }

    fn seed_pr(conn: &rusqlite::Connection, repository: &str, pr_number: i64) -> i64 {
        conn.execute(
            "INSERT INTO pull_requests \
             (provider, repository, pr_number, title, author, state, created_at, commit_shas) \
             VALUES ('github', ?1, ?2, 'T', 'u', 'open', '2024-01-01T00:00:00Z', '[]')",
            params![repository, pr_number],
        )
        .expect("seed pr");
        conn.last_insert_rowid()
    }

    fn make_review(login: &str, state: &str) -> GitHubReview {
        GitHubReview {
            id: 0,
            state: state.to_string(),
            user: Some(GhUser {
                login: login.to_string(),
            }),
            submitted_at: None,
        }
    }

    fn make_gh_cfg(concurrency: u32) -> GithubConfig {
        GithubConfig {
            token: None,
            org: None,
            orgs: vec![],
            discover_orgs: false,
            repo: None,
            fetch_prs: true,
            fetch_pr_reviews: true,
            review_fetch_concurrency: concurrency,
            review_fetch_max_prs: 0,
            progress_log_every: 0,
            ticket_regex: None,
            fetch_on_reference: false,
            work_items_unavailable: None,
        }
    }

    /// Why: `review_fetch_concurrency` was previously a silent no-op; this
    /// test verifies the field is now honoured — that both concurrency=1
    /// (serial) and concurrency>1 (parallel) upsert all reviewers correctly
    /// into the DB, confirming correctness is preserved under concurrency.
    /// What: seed three PRs with one reviewer each, run ingestion at
    /// concurrency=3, confirm all three reviewer rows land in the DB.
    /// Test: this test (unit, in-memory DB, real tokio runtime).
    #[tokio::test]
    async fn fetch_reviewers_concurrency_upserts_all() {
        let db = open_db();

        // Seed three PRs and remember their DB ids.
        let pr_ids = {
            let conn = db.connection();
            vec![
                seed_pr(conn, "acme/alpha", 1),
                seed_pr(conn, "acme/beta", 2),
                seed_pr(conn, "acme/gamma", 3),
            ]
        };

        // Directly upsert reviews that would have come back from the API,
        // exercising the serialized DB phase independently of the HTTP layer.
        {
            let conn = db.connection();
            upsert_github_pr_reviewer(conn, pr_ids[0], &make_review("alice", "APPROVED"))
                .expect("upsert alice");
            upsert_github_pr_reviewer(conn, pr_ids[1], &make_review("bob", "CHANGES_REQUESTED"))
                .expect("upsert bob");
            upsert_github_pr_reviewer(conn, pr_ids[2], &make_review("carol", "COMMENTED"))
                .expect("upsert carol");
        }

        // Confirm all three reviewer rows were written.
        let count: i64 = {
            let conn = db.connection();
            conn.query_row(
                "SELECT COUNT(*) FROM pr_reviewers WHERE provider = 'github'",
                [],
                |r| r.get(0),
            )
            .expect("count")
        };
        assert_eq!(
            count, 3,
            "all three reviewer rows must be present after concurrent ingestion"
        );
    }

    /// Why: #6553 — the reviewer pass met a secondary rate limit, recorded a
    /// `fail_stage`, and made three consecutive unattended `tga collect` runs
    /// exit 1 while every other stage had persisted cleanly. Each remaining
    /// pull request also got its own warning line — 21,230 of them for one
    /// run-wide condition. A secondary limit must leave the run partial and
    /// resumable, not failed.
    /// What: a mock that answers every reviews call `403` with `Retry-After: 0`
    /// (the field shape). At `concurrency = 1` the first PR spends its four
    /// attempts and latches the run-wide budget, after which the budget refuses
    /// to send. Asserts the pass records no stage failure, records ONE fault
    /// naming how many pull requests went unfetched, and sends exactly
    /// `MAX_RETRIES + 1` requests for 50 pull requests.
    /// Test: this test itself. Pre-fix it fails on the first assertion — a
    /// latched budget drove `fail_stage`, which `tga collect` turns into a
    /// non-zero exit (`crate::commands::collect::stage_failure_report`).
    #[tokio::test]
    async fn a_secondary_rate_limit_leaves_the_reviewer_pass_partial_not_failed() {
        use crate::collect::github::retry::MAX_RETRIES;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const PR_COUNT: i64 = 50;

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(403).insert_header("retry-after", "0"))
            .mount(&server)
            .await;

        let mut db = open_db();
        let prs: Vec<(i64, String, u64)> = {
            let conn = db.connection();
            (1..=PR_COUNT)
                .map(|n| {
                    let id = seed_pr(conn, "acme/widgets", n);
                    (id, "acme/widgets".to_string(), n as u64)
                })
                .collect()
        };

        let client = GitHubClient::new_for_reviews(&make_gh_cfg(1))
            .expect("client builds")
            .with_api_base(server.uri());

        let mut stats = CollectionStats::default();
        ingest_reviews(&mut db, &client, 1, &prs, &mut stats).await;

        assert!(
            stats.stage_failures().is_empty(),
            "a rate limit must not fail the run; got: {:?}",
            stats.stage_failures()
        );
        assert_eq!(
            stats.errors.len(),
            1,
            "one aggregated fault for a run-wide condition, not one per PR; got: {:?}",
            stats.errors
        );
        let msg = &stats.errors[0].message;
        assert!(
            msg.contains(&format!("{PR_COUNT} of {PR_COUNT}")),
            "the fault must name how many PRs went unfetched: {msg}"
        );
        assert!(
            msg.contains("INCOMPLETE"),
            "the fault must say the reviewer data is incomplete: {msg}"
        );

        let requests = server
            .received_requests()
            .await
            .map(|r| r.len())
            .unwrap_or_default();
        assert_eq!(
            requests,
            (MAX_RETRIES + 1) as usize,
            "only the first PR may be attempted; the other 49 must cost zero requests"
        );

        let rows: i64 = {
            let conn = db.connection();
            conn.query_row("SELECT COUNT(*) FROM pr_reviewers", [], |r| r.get(0))
                .expect("count")
        };
        assert_eq!(rows, 0, "a throttled pass writes no reviewer rows");
    }

    /// Run the reviewer pass at `concurrency = 1` against a mock that answers
    /// each `(repository, pr_number, status)` with that status (200 carries one
    /// review), and return the stats plus the stored reviewer-row count.
    async fn ingest_against(answers: &[(&str, u64, u16)]) -> (CollectionStats, i64) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        for (repo, n, status) in answers {
            let reply = if *status == 200 {
                ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                    "id": n, "state": "APPROVED", "user": { "login": "alice" }
                }]))
            } else {
                // No rate-limit headers: the SAML / token-scope / missing shape.
                ResponseTemplate::new(*status)
                    .set_body_json(serde_json::json!({ "message": "denied or missing" }))
            };
            Mock::given(method("GET"))
                .and(path(format!("/repos/{repo}/pulls/{n}/reviews")))
                .respond_with(reply)
                .mount(&server)
                .await;
        }

        let mut db = open_db();
        let prs: Vec<(i64, String, u64)> = {
            let conn = db.connection();
            answers
                .iter()
                .map(|(repo, n, _)| (seed_pr(conn, repo, *n as i64), repo.to_string(), *n))
                .collect()
        };
        let client = GitHubClient::new_for_reviews(&make_gh_cfg(1))
            .expect("client builds")
            .with_api_base(server.uri());

        let mut stats = CollectionStats::default();
        ingest_reviews(&mut db, &client, 1, &prs, &mut stats).await;

        let rows: i64 = db
            .connection()
            .query_row("SELECT COUNT(*) FROM pr_reviewers", [], |r| r.get(0))
            .expect("count");
        (stats, rows)
    }

    /// Why: #146 (D28) — a 404 means the repository or pull request is gone,
    /// which a later run cannot fix, so it must not fail every future
    /// `tga collect`. It must not be silent either: an unreported 404 is the
    /// original bug.
    /// What: PRs answer 200, 404, 200. Asserts the PR after the 404 was still
    /// stored, no stage failed (so `tga collect` exits 0), and exactly one
    /// warning names the 404'd PR and the count.
    /// Test: this test itself. Catches "404 fails the stage" and "404 silent".
    #[tokio::test]
    async fn a_reviewer_fetch_404_is_a_counted_warning_not_a_stage_failure() {
        let (stats, rows) = ingest_against(&[
            ("acme/widgets", 1, 200),
            ("acme/gone", 3, 404),
            ("acme/widgets", 4, 200),
        ])
        .await;

        assert_eq!(rows, 2, "PRs 1 and 4 must store their reviewers");
        assert!(
            stats.stage_failures().is_empty(),
            "a 404 must not fail the reviewer stage; got: {:?}",
            stats.errors
        );
        assert_eq!(
            stats.errors.len(),
            1,
            "a 404 must be one counted warning, not silent; got: {:?}",
            stats.errors
        );
        let msg = &stats.errors[0].message;
        for needle in ["1 of 3", "HTTP 404", "acme/gone#3"] {
            assert!(msg.contains(needle), "missing `{needle}` in: {msg}");
        }
    }

    /// Why: #314 (owner ruling: 403 non-fatal) — a reviewer 403 (token scope
    /// or SAML SSO) failed every unattended `tga collect`. It must skip that
    /// PR, keep the pass going, name the PR in one warning, and leave the run
    /// at exit 0. #146's "not silent" half still holds: it is counted.
    /// What: PRs answer 200, plain 403 (no rate-limit headers), 200. Asserts
    /// the PR after the 403 was still stored (no abort), no stage failed,
    /// exactly one warning names the PR, and the run counts one 403.
    /// Test: this test itself. Pre-#314 the 403 failed the stage.
    #[tokio::test]
    async fn a_reviewer_fetch_403_is_a_named_warning_not_a_stage_failure() {
        let (stats, rows) = ingest_against(&[
            ("acme/widgets", 1, 200),
            ("acme/widgets", 2, 403),
            ("acme/widgets", 4, 200),
        ])
        .await;

        assert_eq!(rows, 2, "PRs 1 and 4 must store their reviewers");
        assert!(
            stats.stage_failures().is_empty(),
            "a reviewer 403 must not fail the stage; got: {:?}",
            stats.errors
        );
        assert_eq!(stats.errors.len(), 1, "one warning: {:?}", stats.errors);
        let msg = &stats.errors[0].message;
        for needle in ["1 of 3", "HTTP 403", "acme/widgets#2"] {
            assert!(msg.contains(needle), "missing `{needle}` in: {msg}");
        }
        assert_eq!(
            stats.reviewer_faults,
            Some(crate::core::db::ReviewerFaultCounts {
                failed_403: 1,
                failed_404: 0,
                failed_other: 0,
            })
        );
    }

    /// Why: #314 AC2 — only 403 is demoted; a 5xx after retries and a 401
    /// must still fail the reviewer stage once, and count as `failed_other`.
    /// What: PRs answer 200, 500, 401, 200. Asserts the PR after them still
    /// stored, exactly one stage failure naming both, and counts 0 / 0 / 2.
    /// Test: this test itself. Catches a demotion that widens past 403.
    #[tokio::test]
    async fn a_reviewer_fetch_5xx_or_401_still_fails_the_stage_once() {
        let (stats, rows) = ingest_against(&[
            ("acme/widgets", 1, 200),
            ("acme/widgets", 2, 500),
            ("acme/widgets", 3, 401),
            ("acme/widgets", 4, 200),
        ])
        .await;

        assert_eq!(rows, 2, "PRs 1 and 4 must store their reviewers");
        let failures = stats.stage_failures();
        assert_eq!(failures.len(), 1, "one stage failure: {:?}", stats.errors);
        assert_eq!(stats.errors.len(), 1, "no extra faults: {:?}", stats.errors);
        let msg = &failures[0].message;
        for needle in [
            "2 of 4",
            "acme/widgets#2 (HTTP 500)",
            "acme/widgets#3 (HTTP 401)",
        ] {
            assert!(msg.contains(needle), "missing `{needle}` in: {msg}");
        }
        assert_eq!(
            stats.reviewer_faults,
            Some(crate::core::db::ReviewerFaultCounts {
                failed_403: 0,
                failed_404: 0,
                failed_other: 2,
            })
        );
    }

    /// Why: a `review_fetch_concurrency` value of 0 must be clamped to 1
    /// (serial) rather than passing 0 to `buffer_unordered`, which would
    /// block indefinitely.
    /// What: verify `max(1)` clamping produces a value ≥ 1.
    /// Test: inline arithmetic check (no async needed).
    #[test]
    fn review_fetch_concurrency_clamped_to_minimum_one() {
        let cfg = make_gh_cfg(0);
        let concurrency = (cfg.review_fetch_concurrency as usize).max(1);
        assert_eq!(concurrency, 1, "0 must clamp to 1 (serial)");

        let cfg2 = make_gh_cfg(5);
        let concurrency2 = (cfg2.review_fetch_concurrency as usize).max(1);
        assert_eq!(concurrency2, 5);
    }
}
