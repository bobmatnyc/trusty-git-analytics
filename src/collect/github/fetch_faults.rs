//! Per-item GitHub fetch failures, tallied and turned into run faults (#146).
//!
//! Why: the PR-list fetch and the reviewer fetch both caught a per-item error,
//! logged a warning, and carried on, so a field run dropped 20,916 HTTP 403s
//! and 119 HTTP 404s and still reported 0 failures. Both passes now apply the
//! same rule (owner ruling D28), and it lives here so the two cannot drift.
//! What: [`FetchFaults`] collects each failed item with its HTTP status. A 404
//! becomes one [`FaultSeverity::ItemSkipped`] warning (exit 0): the repository
//! or pull request is gone, and a re-run cannot fix that. Every other failure
//! — a 403, a 5xx after retries, a transport or parse error — becomes one
//! [`FaultSeverity::StageFailed`] fault, which makes `tga collect` exit
//! non-zero. Rate limits never reach this type; #6553 handles them upstream.
//! #314: on the reviewer pass only, a 403 is one named `ItemSkipped` warning
//! instead ([`FetchFaults::with_nonfatal_403`]); the PR-list pass keeps 403
//! fatal. [`FetchFaults::counts`] feeds the per-run fault row.
//! Test: `crate::collect::github_pipeline::tests::a_reviewer_fetch_404_is_a_counted_warning_not_a_stage_failure`,
//! `crate::collect::github_pipeline::tests::a_reviewer_fetch_403_is_a_named_warning_not_a_stage_failure`,
//! `tests` (this module's own),
//! `crate::collect::pr_pipeline::tests::a_pr_list_404_is_a_counted_warning_not_a_stage_failure`,
//! `crate::collect::pr_pipeline::tests::a_pr_list_403_fails_the_stage_once`.
//!
//! [`FaultSeverity::ItemSkipped`]: crate::collect::FaultSeverity::ItemSkipped
//! [`FaultSeverity::StageFailed`]: crate::collect::FaultSeverity::StageFailed

use std::collections::BTreeMap;

use crate::collect::errors::CollectError;
use crate::collect::fault::CollectionFault;
use crate::core::db::ReviewerFaultCounts;

/// Most failed items one fault message lists by name; the rest are counted.
const MAX_LISTED: usize = 20;

/// The HTTP status a fetch error carries, if GitHub answered at all.
///
/// A non-success response reaches the caller as [`CollectError::Http`] via
/// `error_for_status`, or (#320) a reviews 403 rate limit as
/// [`CollectError::GitHubRateLimit403`]; every other variant has no status.
pub(crate) fn http_status(err: &CollectError) -> Option<u16> {
    match err {
        CollectError::Http(e) => e.status().map(|s| s.as_u16()),
        // #320: still a 403 for the #314 per-run counts.
        CollectError::GitHubRateLimit403 { .. } => Some(403),
        _ => None,
    }
}

/// Pass a success response through; turn a failure into its error.
///
/// Why: #320 — the reviewer pass holds a 403'd pull request out of capped
/// selection for a retry horizon, which is wrong for a rate-limit 403.
/// GitHub sends some secondary-rate-limit 403s with neither `Retry-After` nor
/// `x-ratelimit-remaining: 0`; only the body message ("You have exceeded a
/// secondary rate limit ...") says so, and `error_for_status` drops the body.
/// What: a success is returned unchanged. A 403 with rate-limit headers, or
/// whose body mentions "rate limit" (case-insensitive), becomes
/// [`CollectError::GitHubRateLimit403`]. Every other failure, including a 403
/// whose body cannot be read, is the usual [`CollectError::Http`].
/// Test: `crate::collect::github_pipeline::retry_horizon_tests::a_rate_limit_403_is_not_held_but_a_permission_403_is`.
pub(crate) async fn reviews_response(
    resp: reqwest::Response,
) -> Result<reqwest::Response, CollectError> {
    let Err(err) = resp.error_for_status_ref().map(|_| ()) else {
        return Ok(resp);
    };
    if resp.status() != reqwest::StatusCode::FORBIDDEN {
        return Err(err.into());
    }
    if crate::collect::github::budget::rate_limit_delay(403, resp.headers()).is_some() {
        return Err(CollectError::GitHubRateLimit403 {
            message: "rate-limit headers present".to_string(),
        });
    }
    // #320: an unreadable body is treated as a permission 403 (held back).
    let body = resp.text().await.unwrap_or_default();
    if body.to_ascii_lowercase().contains("rate limit") {
        return Err(CollectError::GitHubRateLimit403 {
            message: body.chars().take(200).collect(),
        });
    }
    Err(err.into())
}

/// Wording for one pass's fault messages.
pub(crate) struct FaultWording<'a> {
    /// Message prefix naming the pass, e.g. `github reviewers`.
    pub(crate) label: &'a str,
    /// What one item is, plural form, e.g. `pull request(s)`.
    pub(crate) noun: &'a str,
    /// The fetch that failed, e.g. `reviewer fetch`.
    pub(crate) fetch: &'a str,
    /// What the failure cost, e.g. `got no reviewer rows`.
    pub(crate) lost: &'a str,
}

/// Failed items of one fetch pass, split by how the run must treat them.
///
/// [`Default`] is the #146 rule (PR-list pass): only a 404 is non-fatal.
/// [`Self::with_nonfatal_403`] is the reviewer pass's rule (#314).
#[derive(Debug, Default)]
pub(crate) struct FetchFaults {
    /// Items that answered HTTP 404.
    missing: Vec<String>,
    /// Items that answered HTTP 403, when 403 is non-fatal (#314).
    forbidden: Vec<String>,
    /// Every other failure, with its status when GitHub answered.
    failed: Vec<(String, Option<u16>)>,
    /// Whether a 403 is a warning rather than a stage failure (#314).
    nonfatal_403: bool,
}

impl FetchFaults {
    /// A tally for the reviewer pass, where an HTTP 403 is non-fatal.
    ///
    /// Why: #314 (owner ruling) — a reviewer 403 means the token lacks scope
    /// or SAML SSO for that repository; failing the whole `tga collect` for
    /// it made `fetch_pr_reviews` unusable unattended. The PR is never marked
    /// reviews-checked, so the next run selects it again.
    /// What: 403s become one [`FaultSeverity::ItemSkipped`] warning naming the
    /// pull requests; 404 is unchanged and every other status stays fatal.
    /// Test: `tests::a_reviewer_403_is_a_warning_naming_the_prs_not_a_stage_failure`,
    /// `tests::every_other_reviewer_failure_keeps_its_pre_314_severity`.
    ///
    /// [`FaultSeverity::ItemSkipped`]: crate::collect::FaultSeverity::ItemSkipped
    pub(crate) fn with_nonfatal_403() -> Self {
        Self {
            nonfatal_403: true,
            ..Self::default()
        }
    }

    /// Record one failed item (`owner/repo` or `owner/repo#N`).
    pub(crate) fn record(&mut self, item: String, status: Option<u16>) {
        match status {
            Some(404) => self.missing.push(item),
            // #314: demoted only on the reviewer tally.
            Some(403) if self.nonfatal_403 => self.forbidden.push(item),
            _ => self.failed.push((item, status)),
        }
    }

    /// The tally as the run row's counts (#314).
    ///
    /// What: 403s (demoted or not), 404s, and every other failure including
    /// a status-less one.
    /// Test: `tests::counts_split_403_404_and_everything_else`.
    pub(crate) fn counts(&self) -> ReviewerFaultCounts {
        let fatal_403 = self.failed.iter().filter(|(_, s)| *s == Some(403)).count();
        ReviewerFaultCounts {
            failed_403: self.forbidden.len() + fatal_403,
            failed_404: self.missing.len(),
            failed_other: self.failed.len() - fatal_403,
        }
    }

    /// Turn the tally into at most two faults: one warning for the 404s, one
    /// stage failure for everything else. `total` is how many items the pass
    /// attempted. Items are sorted so the text does not depend on completion
    /// order.
    pub(crate) fn into_faults(
        mut self,
        w: &FaultWording<'_>,
        total: usize,
    ) -> Vec<CollectionFault> {
        let mut out = Vec::new();
        if !self.missing.is_empty() {
            self.missing.sort();
            out.push(CollectionFault::item_skipped(format!(
                "{}: {} of {total} {} answered HTTP 404 on the {} and {}: {}. The repository \
                 or pull request is gone, renamed, or not visible to the token (see #146)",
                w.label,
                self.missing.len(),
                w.noun,
                w.fetch,
                w.lost,
                listed(self.missing.iter().map(String::clone)),
            )));
        }
        if !self.forbidden.is_empty() {
            // #314: named and counted, never a stage failure.
            self.forbidden.sort();
            out.push(CollectionFault::item_skipped(format!(
                "{}: {} of {total} {} answered HTTP 403 on the {} and {}: {}. The token lacks \
                 the scope or SAML SSO authorization for that repository; these keep no \
                 reviews-checked marker, so the next `tga collect` selects them again (see #314)",
                w.label,
                self.forbidden.len(),
                w.noun,
                w.fetch,
                w.lost,
                listed(self.forbidden.iter().map(String::clone)),
            )));
        }
        if !self.failed.is_empty() {
            self.failed.sort();
            let mut counts = BTreeMap::<String, usize>::new();
            for (_, status) in &self.failed {
                *counts.entry(status_label(*status)).or_default() += 1;
            }
            let counts = counts
                .iter()
                .map(|(l, n)| format!("{l}: {n}"))
                .collect::<Vec<_>>()
                .join(", ");
            out.push(CollectionFault::stage_failed(format!(
                "{}: {} of {total} {} failed the {} and {} ({counts}): {}. An HTTP 403 usually \
                 means the token lacks the scope or SAML SSO authorization for that repository \
                 (see #146)",
                w.label,
                self.failed.len(),
                w.noun,
                w.fetch,
                w.lost,
                listed(
                    self.failed
                        .iter()
                        .map(|(item, s)| format!("{item} ({})", status_label(*s)))
                ),
            )));
        }
        out
    }
}

/// `HTTP 403`, or `no HTTP status` for a failure GitHub never answered.
fn status_label(status: Option<u16>) -> String {
    match status {
        Some(code) => format!("HTTP {code}"),
        None => "no HTTP status".to_string(),
    }
}

/// Join the first [`MAX_LISTED`] items and count the rest.
fn listed(items: impl ExactSizeIterator<Item = String>) -> String {
    let n = items.len();
    let mut s = items.take(MAX_LISTED).collect::<Vec<_>>().join(", ");
    if n > MAX_LISTED {
        s.push_str(&format!(", and {} more", n - MAX_LISTED));
    }
    s
}

// #314: the reviewer pass's 403 policy and the per-run counts.
#[cfg(test)]
#[path = "fetch_faults_tests.rs"]
mod tests;
