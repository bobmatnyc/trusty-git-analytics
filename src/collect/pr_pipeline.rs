//! Draining and persisting the concurrent pull-request fetch.
//!
//! Why: the fetch fans out across providers on a `JoinSet` and every result has
//! four possible dispositions — the task panicked, no provider matched the
//! returned name, the fetch failed, or the store failed. Each maps to a
//! different [`crate::collect::CollectionFault`] severity, and keeping that
//! mapping in one place is what stops a half-persisted run from reporting
//! success. Extracted from [`crate::collect::collector`] for the same reason
//! [`crate::collect::github_pipeline`] was: that module is on a frozen SLOC
//! budget.
//!
//! What: [`drain_and_store_pull_requests`] awaits every spawned fetch, matches
//! each result back to the provider that produced it, and persists the batch.
//!
//! Test: `crate::collect::correlate::tests` covers what the persisted rows then
//! feed; the fault severities are covered by
//! `crate::commands::collect::tests::a_failed_stage_makes_collect_exit_non_zero`.

use std::collections::BTreeMap;
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tracing::info;

use crate::collect::collector::CollectionStats;
use crate::collect::errors::Result;
use crate::collect::phase_progress::{PhaseOutcome, PhaseProgress};
use crate::collect::pr_listing::{
    store_batch, watermarks_for_run, PrBatch, PrListing, PR_BATCH_QUEUE,
};
use crate::collect::pr_provider::PrProvider;
use crate::core::db::Database;
use crate::core::models::PullRequest;

/// Await every spawned pull-request fetch and persist what came back.
///
/// Why: see the module header — one place decides which failures reach the
/// process exit code. A fetch or store that failed wholesale is
/// [`CollectionStats::fail_stage`], because that provider's data is absent from
/// the database; a payload anomaly that cost only some harvested detail is
/// [`CollectionStats::skip_item`].
///
/// What: drains `set`, matches each `(provider_name, result)` pair back to its
/// entry in `providers`, records an empty-source-branch anomaly (#5734) and
/// the provider's per-repository fetch faults (#146), then calls that
/// provider's `store_pull_requests`. Every disposition is recorded; none
/// aborts the drain, so one bad provider cannot cost the others.
///
/// #5734: a provider that answers with `Some("")` for a head ref made a claim
/// and the claim was empty, which is an anomaly worth reporting. `None` means
/// the provider never claimed to supply one — Bitbucket today — and is silent
/// by design. Collapsing the two would make a broken payload indistinguishable
/// from a branch harvest that legitimately found nothing.
///
/// #334: the drain is the `pr-fetch` phase of [`PhaseProgress`], one item per
/// provider.
///
/// #337: this is the end-of-run path only — the streamed drain with no
/// batches. The collector calls [`drain_streamed_pull_requests`].
///
/// Test: `tests::blank_head_ref_is_recorded_as_a_skipped_item`,
/// `tests::a_pr_list_404_is_a_counted_warning_not_a_stage_failure`,
/// `tests::a_pr_list_403_fails_the_stage_once`,
/// `crate::collect::github_pipeline::progress_tests::the_pr_fetch_logs_start_progress_and_end_per_repo`.
#[cfg(test)]
pub(super) async fn drain_and_store_pull_requests(
    set: JoinSet<(String, Result<Vec<PullRequest>>)>,
    providers: &[Arc<dyn PrProvider + Send + Sync>],
    db: &mut Database,
    stats: &mut CollectionStats,
) {
    let (sink, batches) = mpsc::channel(1);
    drop(sink);
    drain_streamed_pull_requests(set, batches, providers, db, stats).await;
}

/// The spawned PR listings: each task returns its provider name and any rows
/// it did not stream.
pub(super) type ListingTasks = JoinSet<(String, Result<Vec<PullRequest>>)>;

/// Spawn one streamed listing per provider (#337).
///
/// What: each provider gets a [`PrListing`] over one shared channel, carrying
/// its stored watermarks from [`watermarks_for_run`] (none when `full`). The
/// returned receiver closes once every listing task has ended.
/// Test: `crate::collect::pr_listing::pr_listing_tests::an_incremental_walk_stops_at_the_watermark_page`.
pub(super) fn spawn_listings(
    providers: &[Arc<dyn PrProvider + Send + Sync>],
    db: &Database,
    full: bool,
) -> (ListingTasks, mpsc::Receiver<PrBatch>) {
    let (sink, batches) = mpsc::channel(PR_BATCH_QUEUE);
    let mut set = JoinSet::new();
    for p in providers {
        let p = Arc::clone(p);
        let name = p.name().to_string();
        let listing = PrListing::new(sink.clone(), watermarks_for_run(db, &name, full));
        set.spawn(async move {
            let result = p.list_pull_requests(listing).await;
            (name, result)
        });
    }
    (set, batches)
}

/// Await every spawned pull-request listing, storing each repository's batch
/// as it arrives (#337).
///
/// Why: the end-of-run store lost every PR row of a collect killed
/// mid-listing. Storing each [`PrBatch`] when it arrives keeps every
/// repository listed before the kill.
/// What: alternates between `batches` (preferred) and `set`. Each batch is
/// stored by [`store_batch`] in its own transaction with its watermark; a
/// failed store is a stage failure naming the repository. Each finished task
/// is handled as [`drain_and_store_pull_requests`] describes, and any rows
/// it returned are stored at that point. Blank head refs (#5734) are counted
/// over both paths and recorded once per provider at the end.
/// Test: `crate::collect::pr_listing::pr_listing_tests::an_aborted_collect_keeps_every_repo_listed_before_the_abort`,
/// plus every test of [`drain_and_store_pull_requests`].
pub(super) async fn drain_streamed_pull_requests(
    mut set: JoinSet<(String, Result<Vec<PullRequest>>)>,
    mut batches: mpsc::Receiver<PrBatch>,
    providers: &[Arc<dyn PrProvider + Send + Sync>],
    db: &mut Database,
    stats: &mut CollectionStats,
) {
    // #334: one line per provider, plus the heartbeat while they all run.
    let progress = PhaseProgress::start("pr-fetch", set.len(), 1);
    let failures_before = stats.errors.len();
    let mut blank: BTreeMap<String, usize> = BTreeMap::new();
    loop {
        // #337: a batch is stored before a finished task is handled, so a
        // provider's rows land as soon as each repository is listed.
        let joined = tokio::select! {
            biased;
            Some(batch) = batches.recv() => {
                store_streamed(&batch, providers, db, stats, &mut blank);
                continue;
            }
            joined = set.join_next() => joined,
        };
        let Some(joined) = joined else { break };
        let (provider_name, fetch_result) = match joined {
            Ok(t) => t,
            Err(e) => {
                stats.fail_stage(format!("PR fetch task panicked: {e}"));
                continue;
            }
        };
        let prs = match fetch_result {
            Ok(prs) => prs,
            Err(e) => {
                stats.fail_stage(format!("{provider_name} PR fetch failed: {e}"));
                continue;
            }
        };
        progress.begin(&provider_name);
        progress.item_done();
        let Some(provider) = providers.iter().find(|p| p.name() == provider_name) else {
            stats.fail_stage(format!(
                "internal: no provider registered for '{provider_name}' when storing PRs"
            ));
            continue;
        };
        *blank.entry(provider_name.clone()).or_default() += count_blank_head_refs(&prs);
        // #6084: a walk that stopped at a cap returns rows that look complete.
        // Recording each notice is what keeps the shortfall visible.
        for notice in provider.fetch_notices() {
            stats.skip_item(format!("{provider_name}: {notice}"));
        }
        // #146: a skipped repository is a fault at the severity the provider
        // chose (404 a warning, anything else a stage failure), never silent.
        stats.errors.extend(provider.fetch_faults());
        match provider.store_pull_requests(db, &prs) {
            Ok(n) => {
                info!(provider = %provider_name, prs = n, "stored pull requests");
                stats.prs_fetched += n;
            }
            Err(e) => {
                stats.fail_stage(format!("{provider_name} PR store failed: {e}"));
            }
        }
    }
    // #337: every task has ended, so every sender is gone; store what is left.
    while let Ok(batch) = batches.try_recv() {
        store_streamed(&batch, providers, db, stats, &mut blank);
    }
    for (provider_name, n) in &blank {
        record_blank_count(stats, provider_name, *n);
    }
    // #334: any fault recorded by this drain makes the phase partial.
    progress.finish(if stats.errors.len() > failures_before {
        PhaseOutcome::Partial
    } else {
        PhaseOutcome::Complete
    });
}

/// Record pull requests whose provider claimed a source branch and gave an
/// empty one (#5734).
///
/// Why: without this the branch harvest fails open — a provider returning blank
/// refs yields zero keys, which looks exactly like a repository whose branches
/// carry no ticket keys.
/// What: counts `Some("")` head refs and records ONE `skip_item` naming the
/// count. `None` is skipped: that is "no claim made", not a fault.
/// Test: `tests::blank_head_ref_is_recorded_as_a_skipped_item`,
/// `tests::absent_head_ref_is_not_a_fault`.
#[cfg(test)]
fn record_blank_head_refs(stats: &mut CollectionStats, provider: &str, prs: &[PullRequest]) {
    record_blank_count(stats, provider, count_blank_head_refs(prs));
}

/// Pull requests in `prs` whose provider claimed an empty source branch.
fn count_blank_head_refs(prs: &[PullRequest]) -> usize {
    prs.iter()
        .filter(|p| p.head_ref.as_deref() == Some(""))
        .count()
}

/// Record ONE `skip_item` naming `blank` empty source branches, if any.
fn record_blank_count(stats: &mut CollectionStats, provider: &str, blank: usize) {
    if blank > 0 {
        stats.skip_item(format!(
            "{provider}: {blank} pull request(s) reported an empty source branch; \
             no branch ticket key harvested for them"
        ));
    }
}

/// Store one streamed batch through its provider (#337).
///
/// A batch naming no registered provider, or a failed store, is a stage
/// failure naming the repository; the transaction leaves nothing of it.
fn store_streamed(
    batch: &PrBatch,
    providers: &[Arc<dyn PrProvider + Send + Sync>],
    db: &Database,
    stats: &mut CollectionStats,
    blank: &mut BTreeMap<String, usize>,
) {
    let Some(provider) = providers.iter().find(|p| p.name() == batch.provider) else {
        stats.fail_stage(format!(
            "internal: no provider registered for '{}' when storing PRs",
            batch.provider
        ));
        return;
    };
    *blank.entry(batch.provider.clone()).or_default() += count_blank_head_refs(&batch.prs);
    match store_batch(db, provider.as_ref(), batch) {
        Ok(n) => {
            info!(
                provider = %batch.provider,
                repository = %batch.repository,
                prs = n,
                watermark_advanced = batch.watermark.is_some(),
                "stored pull requests"
            );
            stats.prs_fetched += n;
        }
        Err(e) => stats.fail_stage(format!(
            "{} PR store failed for {}: {e}",
            batch.provider, batch.repository
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::PrState;
    use chrono::Utc;

    fn pr(head_ref: Option<&str>) -> PullRequest {
        PullRequest {
            id: 0,
            pr_number: 1,
            repository: "acme/widgets".into(),
            title: "T".into(),
            author: "ada".into(),
            state: PrState::Merged,
            created_at: Utc::now(),
            merged_at: None,
            commit_shas: "[]".into(),
            fetched_at: "2026-01-01T00:00:00Z".into(),
            head_ref: head_ref.map(str::to_string),
            body_ticket_id: None,
            updated_at: None,
        }
    }

    /// Why: #5734 — an empty source branch harvests nothing, and without a
    /// recorded fault that is indistinguishable from a repository whose
    /// branches simply carry no keys. This is the fail-open the check exists
    /// to close.
    /// What: two blank refs produce one `ItemSkipped` fault naming the count,
    /// and no stage failure — the rest of the batch still persisted.
    /// Test: this test itself.
    #[test]
    fn blank_head_ref_is_recorded_as_a_skipped_item() {
        let mut stats = CollectionStats::default();
        record_blank_head_refs(
            &mut stats,
            "github",
            &[pr(Some("")), pr(Some("feature/PROJ-1")), pr(Some(""))],
        );
        assert_eq!(
            stats.errors.len(),
            1,
            "one aggregated fault, not one per PR"
        );
        assert!(
            stats.stage_failures().is_empty(),
            "a payload anomaly must not reach the exit code"
        );
        let msg = stats.errors[0].message.clone();
        assert!(msg.contains("github"), "{msg}");
        assert!(msg.contains('2'), "the count must be named: {msg}");
    }

    /// Why: `None` means the provider never claimed to supply a source branch —
    /// Bitbucket today. Reporting that as a fault would make every Bitbucket
    /// collection noisy about a feature it does not implement.
    /// What: absent and non-empty head refs record nothing.
    /// Test: this test itself.
    #[test]
    fn absent_head_ref_is_not_a_fault() {
        let mut stats = CollectionStats::default();
        record_blank_head_refs(
            &mut stats,
            "bitbucket",
            &[pr(None), pr(None), pr(Some("feature/PROJ-1"))],
        );
        assert!(stats.errors.is_empty());
    }

    /// `count` open pull requests numbered from `first`, in the list shape.
    fn pulls_json(first: usize, count: usize) -> serde_json::Value {
        (first..first + count)
            .map(|n| {
                serde_json::json!({
                    "number": n, "title": "T", "user": { "login": "ada" },
                    "state": "open", "created_at": "2026-01-01T00:00:00Z",
                    "merged_at": null
                })
            })
            .collect()
    }

    /// A non-success reply with no rate-limit headers: the SAML / token-scope /
    /// renamed-repository shape.
    fn denied(status: u16) -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(status)
            .set_body_json(serde_json::json!({ "message": "denied or missing" }))
    }

    /// Run the GitHub PR-list fetch for `slugs` against `server` through the
    /// real drain, and return the stats.
    async fn drain_github_repos(server: &wiremock::MockServer, slugs: &[&str]) -> CollectionStats {
        use crate::collect::github::GitHubClient;
        use crate::core::config::GithubConfig;

        let cfg = GithubConfig {
            token: None,
            org: None,
            orgs: vec![],
            discover_orgs: false,
            repo: None,
            fetch_prs: true,
            fetch_pr_reviews: false,
            review_fetch_concurrency: 1,
            review_fetch_max_prs: 0,
            progress_log_every: 0,
            ticket_regex: None,
            fetch_on_reference: false,
            work_items_unavailable: None,
        };
        let repos = slugs
            .iter()
            .filter_map(|slug| slug.split_once('/'))
            .map(|(o, r)| (o.to_string(), r.to_string()))
            .collect();
        let client = GitHubClient::new_for_prs(&cfg, repos)
            .expect("client builds")
            .with_api_base(server.uri());
        let provider: Arc<dyn PrProvider + Send + Sync> = Arc::new(client);
        let providers = vec![Arc::clone(&provider)];

        let mut set = JoinSet::new();
        set.spawn(async move { ("github".to_string(), provider.fetch_pull_requests().await) });
        let mut db = Database::open_in_memory().expect("open db");
        let mut stats = CollectionStats::default();
        drain_and_store_pull_requests(set, &providers, &mut db, &mut stats).await;
        stats
    }

    /// Run the GitHub PR-list fetch over `answers` — `(owner/repo, status)`,
    /// where 200 carries one pull request on a single page — and return the
    /// stats.
    async fn drain_github_against(answers: &[(&str, u16)]) -> CollectionStats {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        for (i, (slug, status)) in answers.iter().enumerate() {
            let reply = if *status == 200 {
                ResponseTemplate::new(200).set_body_json(pulls_json(i + 1, 1))
            } else {
                denied(*status)
            };
            Mock::given(method("GET"))
                .and(path(format!("/repos/{slug}/pulls")))
                .respond_with(reply)
                .mount(&server)
                .await;
        }
        let slugs: Vec<&str> = answers.iter().map(|(slug, _)| *slug).collect();
        drain_github_repos(&server, &slugs).await
    }

    /// Run the GitHub PR-list fetch for one repository whose page 1 is a full
    /// page of pull requests and whose page 2 answers `page2_status`; return
    /// the stats.
    async fn drain_github_page2_fails(page2_status: u16) -> CollectionStats {
        use crate::collect::github::client::PAGE_SIZE;
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widgets/pulls"))
            .and(query_param("page", "1"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(pulls_json(1, PAGE_SIZE as usize)),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widgets/pulls"))
            .and(query_param("page", "2"))
            .respond_with(denied(page2_status))
            .mount(&server)
            .await;
        drain_github_repos(&server, &["acme/widgets"]).await
    }

    /// Why: #146 (D28) — the PR-list fetch dropped 119 HTTP 404s (renamed or
    /// deleted repositories) as warnings and the run reported 0 failures. A
    /// 404 cannot be fixed by re-running, so it must not fail the stage; it
    /// must still be counted.
    /// What: repositories answer 200, 404, 200. Asserts both live repositories
    /// stored their pull request, no stage failed (`tga collect` exits 0), and
    /// exactly one warning names the 404'd repository and the count.
    /// Test: this test itself. Catches "404 fails the stage" and "404 silent".
    #[tokio::test]
    async fn a_pr_list_404_is_a_counted_warning_not_a_stage_failure() {
        let stats = drain_github_against(&[
            ("acme/widgets", 200),
            ("acme/gone", 404),
            ("acme/zeta", 200),
        ])
        .await;

        assert_eq!(stats.prs_fetched, 2, "the repos around the 404 still store");
        assert!(
            stats.stage_failures().is_empty(),
            "a 404 must not fail the PR stage; got: {:?}",
            stats.errors
        );
        assert_eq!(
            stats.errors.len(),
            1,
            "a 404 must be one counted warning, not silent; got: {:?}",
            stats.errors
        );
        let msg = &stats.errors[0].message;
        for needle in ["1 of 3", "HTTP 404", "acme/gone"] {
            assert!(msg.contains(needle), "missing `{needle}` in: {msg}");
        }
    }

    /// Why: #146 (D28) — a 403 on one repository's PR list means the token
    /// cannot see it, and the run must not report success over that gap.
    /// What: repositories answer 200, plain 403, 200. Asserts both live
    /// repositories stored their pull request (no abort) and exactly one stage
    /// failure names the repository and its status code.
    /// Test: this test itself. Catches "403 only warns" and "abort on 403".
    #[tokio::test]
    async fn a_pr_list_403_fails_the_stage_once() {
        let stats = drain_github_against(&[
            ("acme/widgets", 200),
            ("acme/secret", 403),
            ("acme/zeta", 200),
        ])
        .await;

        assert_eq!(stats.prs_fetched, 2, "the repos around the 403 still store");
        let failures = stats.stage_failures();
        assert_eq!(
            failures.len(),
            1,
            "a 403 must fail the PR stage exactly once; got: {:?}",
            stats.errors
        );
        assert_eq!(stats.errors.len(), 1, "no extra faults: {:?}", stats.errors);
        let msg = &failures[0].message;
        for needle in ["1 of 3", "HTTP 403: 1", "acme/secret (HTTP 403)"] {
            assert!(msg.contains(needle), "missing `{needle}` in: {msg}");
        }
    }

    /// Why: #146 — a page-2 error used to return `Err` for the whole
    /// repository, discarding every pull request page 1 had already fetched.
    /// Under D28 a 404 exits 0, so that loss would go unnoticed.
    /// What: page 1 is a full page, page 2 answers 404. Asserts all page-1
    /// pull requests are stored, the stage is not failed, and one counted
    /// warning says which pages were lost.
    /// Test: this test itself. Catches "earlier pages dropped" and "partial
    /// fetch recorded with no fault".
    #[tokio::test]
    async fn a_page_2_404_keeps_page_1_and_is_a_counted_warning() {
        use crate::collect::github::client::PAGE_SIZE;

        let stats = drain_github_page2_fails(404).await;

        assert_eq!(
            stats.prs_fetched, PAGE_SIZE as usize,
            "page 1's pull requests must be stored"
        );
        assert!(
            stats.stage_failures().is_empty(),
            "a page-2 404 must not fail the PR stage; got: {:?}",
            stats.errors
        );
        assert_eq!(
            stats.errors.len(),
            1,
            "a partial fetch must be one counted warning; got: {:?}",
            stats.errors
        );
        let msg = &stats.errors[0].message;
        for needle in [
            "1 of 1",
            "HTTP 404",
            "acme/widgets (pull requests after page 1 not collected)",
        ] {
            assert!(msg.contains(needle), "missing `{needle}` in: {msg}");
        }
    }

    /// Why: #146 — as above, but a 403 on page 2 must still fail the stage
    /// while keeping page 1.
    /// What: page 1 is a full page, page 2 answers a plain 403. Asserts all
    /// page-1 pull requests are stored and exactly one stage failure names the
    /// repository, the lost pages and the status code.
    /// Test: this test itself. Catches "earlier pages dropped" and "partial
    /// fetch recorded with no fault".
    #[tokio::test]
    async fn a_page_2_403_keeps_page_1_and_fails_the_stage_once() {
        use crate::collect::github::client::PAGE_SIZE;

        let stats = drain_github_page2_fails(403).await;

        assert_eq!(
            stats.prs_fetched, PAGE_SIZE as usize,
            "page 1's pull requests must be stored"
        );
        let failures = stats.stage_failures();
        assert_eq!(
            failures.len(),
            1,
            "a page-2 403 must fail the PR stage exactly once; got: {:?}",
            stats.errors
        );
        assert_eq!(stats.errors.len(), 1, "no extra faults: {:?}", stats.errors);
        let msg = &failures[0].message;
        for needle in [
            "1 of 1",
            "HTTP 403: 1",
            "acme/widgets (pull requests after page 1 not collected) (HTTP 403)",
        ] {
            assert!(msg.contains(needle), "missing `{needle}` in: {msg}");
        }
    }
}
