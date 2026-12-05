//! Result types of one Stage 1 collection run.
//!
//! Why: #314 adds a field to [`CollectionStats`]; `collector.rs` was already
//! past the 500-line production cap, so the run's result types moved here
//! rather than grow it. `collector` re-exports all three, so every existing
//! path (`crate::collect::collector::CollectionStats`) still resolves.
//! What: [`FetchOutcome`], [`PerRepoFetch`] and [`CollectionStats`],
//! unchanged apart from [`CollectionStats::reviewer_faults`].
//! Test: covered by the tests that name those types.

use crate::collect::fault::CollectionFault;
use crate::core::db::ReviewerFaultCounts;

/// Outcome of a `git fetch origin` attempt for a single repository.
///
/// Why: fetch errors are invisible unless the user reads tracing logs;
/// surfacing them in `CollectionStats` lets the CLI print an actionable
/// end-of-run summary.
/// What: three variants — Success (remote updated), Failed (network/auth error
/// recorded as a string), Skipped (no-fetch flag or no remote configured).
/// Test: covered by `commands::collect` integration tests.
#[derive(Debug, Clone)]
pub enum FetchOutcome {
    /// Remote was fetched successfully.
    Success {
        /// Name of the remote (usually `"origin"`).
        remote: String,
    },
    /// Fetch was attempted but failed.
    Failed {
        /// Name of the remote that was tried.
        remote: String,
        /// Human-readable error description.
        error: String,
    },
    /// Fetch was not attempted.
    Skipped {
        /// Reason the fetch was skipped (e.g. `"--no-fetch"` or `"no remote"`).
        reason: String,
    },
}

/// Per-repository fetch result, collected into [`CollectionStats::fetch_outcomes`].
///
/// Why: groups the display name of the repo with its fetch outcome so the
/// end-of-run summary can be printed without re-querying the git repo.
/// What: plain data carrier.
/// Test: covered by collection pipeline integration tests.
#[derive(Debug, Clone)]
pub struct PerRepoFetch {
    /// Display name of the repository (from config `name` or dir basename).
    pub repo: String,
    /// Outcome of the fetch attempt for this repo.
    pub outcome: FetchOutcome,
}

/// Aggregate statistics for a single pipeline run.
///
/// Why: callers (CLI, integration tests) need a single typed object
/// describing what the run did, both for stdout output and for asserting
/// expectations in tests.
/// What: counter struct populated by [`crate::collect::CollectionPipeline::run`]; the
/// `errors` vec accumulates non-fatal faults, each tagged with whether a whole
/// stage failed or one record was skipped (#5655).
/// Test: covered by `tests::collect_integration_repo` (integration test
/// that runs the pipeline against a fixture repo).
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct CollectionStats {
    /// Number of new commit rows written across all repositories.
    pub commits_collected: usize,
    /// Number of distinct authors observed and upserted.
    pub authors_resolved: usize,
    /// Number of PR rows written (zero if GitHub fetch disabled).
    pub prs_fetched: usize,
    /// Number of GitHub reviewer rows written via the reviews pass (issue #742).
    pub reviewers_fetched: usize,
    /// Number of Linear issues fetched (0 if Linear not configured).
    pub linear_issues_fetched: usize,
    /// Notion activity event rows upserted (#252; 0 without `notion:`).
    pub notion_events: usize,
    /// Distinct Notion actors stored with a NULL email: bots, users with no
    /// email, and users the token cannot list (#252).
    pub notion_unresolved_actors: usize,
    /// Number of `(repo, week)` pairs that were collected this run.
    pub weeks_collected: usize,
    /// Number of `(repo, week)` pairs skipped because already present in
    /// `collection_runs` (and `force` was false).
    pub weeks_skipped: usize,
    /// Number of repositories whose full-history walk was skipped outright
    /// because the extract database was already current at their tips (#6073).
    ///
    /// Why: this is the only observable that separates a skipped walk from a
    /// full re-walk that happens to insert nothing — both leave
    /// `commits_collected` at zero, so a caller (or a test) asserting on that
    /// alone cannot tell whether the walk was avoided.
    /// Test: `crate::collect::git::extractor::tests::unchanged_head_skips_the_walk`.
    pub repos_skipped: usize,
    /// Non-fatal faults encountered, each tagged with its blast radius (#5655).
    ///
    /// Nothing in the pipeline aborts on a fault. A `StageFailed` entry means
    /// that stage's data is absent from the database, which is what
    /// [`Self::stage_failures`] hands the caller so the process exit code can
    /// say so.
    pub errors: Vec<CollectionFault>,
    /// Total `fact_commit_reachability` rows upserted across all repos.
    pub reachability_rows: usize,
    /// Per-repo fetch outcomes (one entry per repository attempted).
    ///
    /// Populated in the per-repo loop; used by the CLI to print the
    /// end-of-collect fetch summary.
    pub fetch_outcomes: Vec<PerRepoFetch>,
    /// #262: repositories whose fetch took more than one attempt, as
    /// `(repo display name, attempts)`. Their final outcome is in
    /// [`Self::fetch_outcomes`]; this only says a retry happened.
    pub fetch_retried: Vec<(String, u32)>,
    /// #314: the GitHub reviewer pass's dropped-fetch counts; `None` when the
    /// pass did not run. `tga collect` stores them in
    /// `collect_run_reviewer_faults`.
    pub reviewer_faults: Option<ReviewerFaultCounts>,
}
