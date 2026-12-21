//! The per-repository pull-request walk of [`GitHubClient`].
//!
//! Why: #337 added the incremental stop to this walk, which pushed
//! `client.rs` over the 500-SLOC cap; a child module keeps access to the
//! client's private page fetch.
//! What: [`GitHubClient::fetch_pull_requests_for_repo`].
//! Test: `crate::collect::pr_listing::pr_listing_tests`,
//! `crate::collect::pr_pipeline::tests`.

use chrono::{DateTime, Utc};

use super::{GitHubClient, PAGE_SIZE};
use crate::collect::errors::CollectError;
use crate::collect::github::budget::FetchBudget;
use crate::collect::pr_listing::reached_watermark;
use crate::core::models::PullRequest;

impl GitHubClient {
    /// Fetch all PRs for a single `(owner, repo)` pair, paginating until
    /// exhausted. Internal helper for [`Self::fetch_pull_requests`].
    ///
    /// Why: #146 — this returned `Err` for an error on any page, which threw
    /// away every pull request the earlier pages had already fetched.
    /// What: returns the pull requests fetched so far, plus `Some((page,
    /// error))` naming the page that failed, or `None` for a complete walk.
    /// #337: pages are ordered by `updated` descending. With `since`, the walk
    /// ends after the first page that reaches it. The `bool` is true when the
    /// page cap ended the walk.
    /// Test: `crate::collect::pr_pipeline::tests::a_page_2_404_keeps_page_1_and_is_a_counted_warning`.
    pub(super) async fn fetch_pull_requests_for_repo(
        &self,
        owner: &str,
        repo: &str,
        budget: &FetchBudget,
        since: Option<DateTime<Utc>>,
    ) -> (Vec<PullRequest>, Option<(u32, CollectError)>, bool) {
        let mut out: Vec<PullRequest> = Vec::new();
        let mut page = 1u32;
        loop {
            let n = match self
                .fetch_pull_request_page(owner, repo, page, budget)
                .await
            {
                Ok(mut prs) => {
                    let n = prs.len();
                    // #337: every later page is older than this one.
                    let reached = since.is_some_and(|wm| reached_watermark(&prs, wm));
                    out.append(&mut prs);
                    if reached {
                        return (out, None, false);
                    }
                    n
                }
                Err(e) => return (out, Some((page, e)), false),
            };
            if n == 0 || (n as u32) < PAGE_SIZE {
                break;
            }
            page += 1;
            if self.page_cap_reached("pulls", &format!("{owner}/{repo}"), page) {
                return (out, None, true);
            }
        }
        (out, None, false)
    }
}
