//! Each merged GitHub pull request's full commit list, from local git refs (#329).
//!
//! Why: `pull_requests.commit_shas` holds only GitHub's `merge_commit_sha`, so
//! a squash- or rebase-merged PR has no link to the commits its author wrote.
//! Listing them through the REST API costs one call per PR; the clone already
//! holds them once the pull heads are fetched.
//! What: [`run`] fetches `refs/pull/*/head` into its own namespace (optional),
//! then for every GitHub PR row of each repository writes
//! `pr_commit_shas`, `pr_commit_list_status` and `pr_commit_list_total`
//! (migration v47). Zero GitHub REST or GraphQL calls; the fetch is a git
//! operation. `commit_shas` is never read for writing and never changed.
//! Test: `pr_commit_list_tests`.
//!
//! # Status precedence
//!
//! Each PR row gets exactly one status. The checks run in this order and the
//! first that applies wins:
//!
//! 1. `not_merged` — `state` is not `merged` and `merged_at` is NULL. Needs no
//!    clone data, so it is decided first. Only rows of a configured
//!    repository get it; other unmerged rows stay NULL.
//! 2. `no_clone` — a merged PR with no configured GitHub clone to read from:
//!    an org-discovered or de-configured repository, or a provider other than
//!    GitHub (no `refs/pull`). Set by [`mark_no_clone`] on a run without
//!    `--repo`. It never replaces a stored `complete` or `capped` list.
//! 3. `repo_shallow` — the clone is shallow. History is cut, so a merge SHA
//!    may look missing and any list may be truncated; no list is stored.
//! 4. `merge_sha_missing` — `commit_shas` does not hold exactly one valid SHA,
//!    or that SHA is not a commit in the clone.
//! 5. `head_missing` — no `refs/pull/N/head`, and the merge commit has fewer
//!    than two parents (no `M^2` to fall back on).
//! 6. `capped` — `git rev-list H --not M^1` yields more than the cap; the
//!    first `cap` SHAs are stored and `total` is the real count.
//! 7. `complete` — otherwise; the whole list is stored.
//!
//! Statuses 1 to 5 store a NULL list and a NULL total.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use git2::{ErrorCode, Oid, Repository, Sort};
use rusqlite::{params, Connection};
use tracing::{info, warn};

use crate::collect::errors::Result;
use crate::collect::git::fetch::{fetch_refspecs_attempt, BoundedFetch};
use crate::collect::git::retry::{retry_transient, with_attempts, RetryBudget, RetryPolicy};

/// Most SHAs stored for one PR; a longer list is stored `capped`.
pub const PR_COMMIT_LIST_CAP: usize = 2000;

/// Default wall-clock bound on one repository's pull-head fetch (#335).
///
/// An incremental `refs/pull/*` fetch takes seconds; 120 s leaves room for a
/// large first fetch while capping a stuck one. The 12-21 weekly saw fetches
/// fail with `unexpected EOF` after 2-7 min each. `--fetch-timeout` overrides it.
pub const DEFAULT_PR_FETCH_TIMEOUT: Duration = Duration::from_secs(120);

/// The refspec that fetches every pull head into `refs/pull/N/head`.
///
/// Never `refs/remotes/origin/*`: the extractor walks that namespace, and pull
/// heads there would be collected as branch commits.
pub const PULL_HEAD_REFSPEC: &str = "+refs/pull/*/head:refs/pull/*/head";

/// The value written to `pull_requests.pr_commit_list_status`.
///
/// Precedence between the variants is in the module doc.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum CommitListStatus {
    /// The whole list is stored.
    Complete,
    /// The first [`PR_COMMIT_LIST_CAP`] SHAs are stored; `total` is the real count.
    Capped,
    /// The PR is open or closed without a merge.
    NotMerged,
    /// No `refs/pull/N/head` and no `M^2`.
    HeadMissing,
    /// No stored merge SHA, or the SHA is not a commit in the clone.
    MergeShaMissing,
    /// The clone is shallow; no list is computed.
    RepoShallow,
    /// A merged PR with no configured GitHub clone to read from.
    NoClone,
}

impl CommitListStatus {
    /// Every status, in the order the summary prints them.
    pub const ALL: [CommitListStatus; 7] = [
        Self::Complete,
        Self::Capped,
        Self::NotMerged,
        Self::HeadMissing,
        Self::MergeShaMissing,
        Self::RepoShallow,
        Self::NoClone,
    ];

    /// The column value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Capped => "capped",
            Self::NotMerged => "not_merged",
            Self::HeadMissing => "head_missing",
            Self::MergeShaMissing => "merge_sha_missing",
            Self::RepoShallow => "repo_shallow",
            Self::NoClone => "no_clone",
        }
    }
}

/// One PR's computed commit list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitList {
    /// The status written to `pr_commit_list_status`.
    pub status: CommitListStatus,
    /// The SHAs, newest first; `None` for statuses without a list.
    pub shas: Option<Vec<String>>,
    /// The real list length; `None` for statuses without a list.
    pub total: Option<i64>,
}

impl CommitList {
    /// A status that stores no list.
    fn without_list(status: CommitListStatus) -> Self {
        Self {
            status,
            shas: None,
            total: None,
        }
    }
}

/// The `pull_requests` fields the computation reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrRow {
    /// `pull_requests.id`.
    pub id: i64,
    /// `pull_requests.pr_number`; names `refs/pull/N/head`.
    pub pr_number: i64,
    /// `state = 'merged'` or `merged_at` set.
    pub merged: bool,
    /// `pull_requests.commit_shas`, the raw JSON text.
    pub commit_shas: String,
}

/// Compute one PR's commit list from the clone.
///
/// Why: #329 option B — the list comes from local refs, not the API.
/// What: applies the module-doc precedence. `shallow` is the repository's
/// `is_shallow()`, read once per repository by the caller. The list is
/// `git rev-list H --not M^1` in topological then time order, newest first,
/// where H is `refs/pull/N/head`, else `M^2` when M has two or more parents.
/// A root merge commit (no parents) hides nothing.
///
/// The order is libgit2's `TOPOLOGICAL | TIME`, not plain `git rev-list`'s.
/// Under committer clock skew the two can order commits differently. The set
/// of SHAs is the same; only which [`PR_COMMIT_LIST_CAP`] commits a `capped`
/// list keeps can differ.
/// Test: `pr_commit_list_tests` (one test per status, plus the M^2 fallback).
///
/// # Errors
///
/// [`CollectError::Git`] when a ref, object or revwalk read fails for a reason
/// other than "not found" (for example a pull ref that does not peel to a
/// commit). The caller keeps the row's prior values.
pub fn compute_commit_list(
    repo: &Repository,
    shallow: bool,
    pr: &PrRow,
    cap: usize,
) -> Result<CommitList> {
    if !pr.merged {
        return Ok(CommitList::without_list(CommitListStatus::NotMerged));
    }
    if shallow {
        return Ok(CommitList::without_list(CommitListStatus::RepoShallow));
    }
    let Some(merge_oid) = single_merge_sha(&pr.commit_shas) else {
        return Ok(CommitList::without_list(CommitListStatus::MergeShaMissing));
    };
    let merge = match repo.find_commit(merge_oid) {
        Ok(c) => c,
        Err(e) if e.code() == ErrorCode::NotFound => {
            return Ok(CommitList::without_list(CommitListStatus::MergeShaMissing));
        }
        Err(e) => return Err(e.into()),
    };

    let head = match pull_head(repo, pr.pr_number)? {
        Some(h) => h,
        None if merge.parent_count() >= 2 => merge.parent_id(1)?,
        None => return Ok(CommitList::without_list(CommitListStatus::HeadMissing)),
    };

    let mut walk = repo.revwalk()?;
    walk.set_sorting(Sort::TOPOLOGICAL | Sort::TIME)?;
    walk.push(head)?;
    if merge.parent_count() > 0 {
        walk.hide(merge.parent_id(0)?)?;
    }
    let mut shas = Vec::new();
    let mut total: i64 = 0;
    for oid in walk {
        let oid = oid?;
        total += 1;
        if shas.len() < cap {
            shas.push(oid.to_string());
        }
    }
    let status = if usize::try_from(total).is_ok_and(|t| t > cap) {
        CommitListStatus::Capped
    } else {
        CommitListStatus::Complete
    };
    Ok(CommitList {
        status,
        shas: Some(shas),
        total: Some(total),
    })
}

/// The merge SHA when `commit_shas` is a JSON array of exactly one valid SHA.
///
/// The GitHub writer stores `["<merge sha>"]` for a merged PR and `[]`
/// otherwise; anything else is not a usable merge SHA.
fn single_merge_sha(commit_shas: &str) -> Option<Oid> {
    let list: Vec<String> = serde_json::from_str(commit_shas).ok()?;
    match list.as_slice() {
        [one] => Oid::from_str(one).ok().filter(|o| !o.is_zero()),
        _ => None,
    }
}

/// The commit `refs/pull/<n>/head` points at, or `None` when the ref is absent.
fn pull_head(repo: &Repository, pr_number: i64) -> Result<Option<Oid>> {
    let name = format!("refs/pull/{pr_number}/head");
    let reference = match repo.find_reference(&name) {
        Ok(r) => r,
        Err(e) if e.code() == ErrorCode::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    match reference.peel_to_commit() {
        Ok(c) => Ok(Some(c.id())),
        // The ref names an object the clone does not have: same as no ref.
        Err(e) if e.code() == ErrorCode::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Read the GitHub PR rows stored for `repository` (`owner/name`).
///
/// GitHub slugs are case-insensitive (#266), so the match ignores case.
///
/// # Errors
///
/// [`CollectError::Db`] on a query failure.
pub fn load_pr_rows(conn: &Connection, repository: &str) -> Result<Vec<PrRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, pr_number, state, merged_at, commit_shas FROM pull_requests \
         WHERE provider = 'github' AND lower(repository) = lower(?1) \
         ORDER BY pr_number",
    )?;
    let rows = stmt
        .query_map(params![repository], |r| {
            let state: String = r.get(2)?;
            let merged_at: Option<String> = r.get(3)?;
            Ok(PrRow {
                id: r.get(0)?,
                pr_number: r.get(1)?,
                merged: state == "merged" || merged_at.is_some(),
                commit_shas: r.get(4)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Write `list` to row `id` unless the three columns already hold it.
///
/// Why: #329 — a re-run over unchanged refs must change zero rows.
/// What: one guarded UPDATE; `IS NOT` compares NULLs as values. Returns the
/// rows changed, 0 or 1.
///
/// # Errors
///
/// [`CollectError::Json`] or [`CollectError::Db`]; the row is unchanged.
pub fn store_commit_list(conn: &Connection, id: i64, list: &CommitList) -> Result<usize> {
    let shas = list.shas.as_ref().map(serde_json::to_string).transpose()?;
    let changed = conn.execute(
        "UPDATE pull_requests \
            SET pr_commit_shas = ?1, pr_commit_list_status = ?2, pr_commit_list_total = ?3 \
          WHERE id = ?4 \
            AND (pr_commit_shas IS NOT ?1 \
                 OR pr_commit_list_status IS NOT ?2 \
                 OR pr_commit_list_total IS NOT ?3)",
        params![shas, list.status.as_str(), list.total, id],
    )?;
    Ok(changed)
}

/// One repository to process: its label, clone path and GitHub slug.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoTarget {
    /// The config label, for logs and the failure list.
    pub name: String,
    /// The local clone.
    pub path: PathBuf,
    /// `owner/name`, as stored in `pull_requests.repository`.
    pub slug: String,
    /// Connect and socket timeout for the fetch, clamped to
    /// [`RunOptions::fetch_deadline`]; `None` uses the deadline (#335).
    pub fetch_timeout: Option<Duration>,
}

/// How [`run`] fetches and caps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOptions {
    /// Fetch [`PULL_HEAD_REFSPEC`] before computing; `false` uses local refs.
    pub fetch: bool,
    /// The remote to fetch from.
    pub remote: String,
    /// Most SHAs stored per PR.
    pub cap: usize,
    /// #335: wall-clock bound on each repository's fetch, including every
    /// retry and the waits between them (#351).
    pub fetch_deadline: Duration,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            fetch: true,
            remote: "origin".to_string(),
            cap: PR_COMMIT_LIST_CAP,
            fetch_deadline: DEFAULT_PR_FETCH_TIMEOUT,
        }
    }
}

/// Per-repository fetch results of one [`run`] (#335).
///
/// Covers every repository whose clone opened. A timed-out or failed fetch
/// falls back to local refs, so those repositories are still processed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FetchCounts {
    /// The pull heads were fetched.
    pub fetched: usize,
    /// The fetch hit the per-repository deadline or a socket timeout.
    pub timed_out: usize,
    /// The fetch failed for another reason.
    pub failed: usize,
    /// No fetch ran: `--no-fetch`, or no such remote.
    pub skipped: usize,
}

/// What one [`run`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunSummary {
    /// Repositories whose rows were computed.
    pub repos_processed: usize,
    /// `(repo label, reason)` for each repository skipped on a failure.
    pub failed_repos: Vec<(String, String)>,
    /// PR rows read across the processed repositories.
    pub prs_examined: usize,
    /// PRs whose computation or write failed; their prior values are kept.
    pub failed_prs: usize,
    /// Rows the run actually changed.
    pub rows_changed: usize,
    /// Computed PRs per status, changed or not.
    pub by_status: BTreeMap<CommitListStatus, usize>,
    /// #329: stored `complete` or `capped` lists kept over a computed
    /// `head_missing` (no successful fetch) or `no_clone`.
    pub lists_kept: usize,
    /// #329: merged PRs (any provider) with a NULL status after the run, from
    /// [`count_unresolved_merged`]; `None` when the run was scoped by `--repo`.
    pub unresolved_merged: Option<usize>,
    /// #335: how each opened repository's fetch ended.
    pub fetch: FetchCounts,
}

impl RunSummary {
    /// True when any repository or PR failed (#329: the command exits non-zero).
    pub fn has_failures(&self) -> bool {
        self.failed_prs > 0 || !self.failed_repos.is_empty()
    }

    /// One line: every status count, the rows changed and the failures.
    pub fn render(&self) -> String {
        let statuses = CommitListStatus::ALL
            .iter()
            .map(|s| {
                format!(
                    "{} {}",
                    self.by_status.get(s).copied().unwrap_or(0),
                    s.as_str()
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let unresolved = self
            .unresolved_merged
            .map(|n| format!("; unresolved_merged={n}"))
            .unwrap_or_default();
        format!(
            "pr-commits: {} repo(s), {} PR(s): {statuses}; {} row(s) changed; \
             {} stored list(s) kept; {} PR(s) failed; {} repo(s) failed; \
             fetch: {} fetched, {} timed out, {} failed, {} skipped{unresolved}",
            self.repos_processed,
            self.prs_examined,
            self.rows_changed,
            self.lists_kept,
            self.failed_prs,
            self.failed_repos.len(),
            // #335: fetch outcomes, separate from repository failures.
            self.fetch.fetched,
            self.fetch.timed_out,
            self.fetch.failed,
            self.fetch.skipped,
        )
    }
}

/// Compute and store commit lists for every PR of every target.
///
/// Why: #329 — a weekly job needs the lists for a repo subset, and one bad
/// repository or PR must not stop the rest.
/// What: per target, opens the clone, fetches [`PULL_HEAD_REFSPEC`] when
/// `opts.fetch`, bounded by `opts.fetch_deadline` (#335). A transient failure
/// is retried inside that deadline with the default [`RetryPolicy`] and one
/// [`RetryBudget`] for the run (#351). A fetch that still times out or fails is logged with one `warn!` naming the repository, and the
/// repository then uses its local refs, like a remote that does not exist.
/// Each outcome is counted in `summary.fetch`. It then reads `is_shallow()`
/// once, and computes and stores each PR. When no fetch ran successfully, a
/// computed `head_missing` never replaces a stored `complete` or `capped`
/// list: the list is kept and counted in `lists_kept`, since a pull ref absent
/// locally may still exist upstream. A repository failure is logged with `warn!`, recorded in
/// `failed_repos`, and its rows are not touched. A PR failure is logged with
/// `warn!`, counted in `failed_prs`, and its row keeps its prior values.
/// Test: `pr_commit_list_tests::a_failed_repo_keeps_prior_values_and_others_run`,
/// `pr_commit_list_tests::a_stalled_fetch_times_out_and_later_repos_run`,
/// `pr_commit_list_tests::a_failed_fetch_falls_back_to_local_refs`,
/// `pr_commit_list_tests::an_eof_then_a_success_stores_the_list`,
/// `pr_commit_list_tests::a_failed_write_keeps_prior_values_and_others_run`,
/// `pr_commit_list_tests::a_rerun_with_unchanged_refs_changes_no_rows`,
/// `pr_commit_list_tests::without_a_fetch_head_missing_keeps_a_stored_list`.
pub fn run(conn: &Connection, targets: &[RepoTarget], opts: &RunOptions) -> RunSummary {
    run_with(conn, targets, opts, &GitFetchIo)
}

/// The fetch, clock and sleep [`run`] uses, so tests need no real waits (#351).
pub(crate) trait FetchIo {
    /// One pull-head fetch of `target`, bounded by `left`.
    fn attempt(
        &self,
        repo: &Repository,
        target: &RepoTarget,
        opts: &RunOptions,
        left: Duration,
    ) -> Result<BoundedFetch>;
    /// The current time.
    fn now(&self) -> Instant;
    /// Wait for `delay`.
    fn sleep(&self, delay: Duration);
}

/// The real [`FetchIo`]: libgit2, the system clock and a blocking sleep.
pub(crate) struct GitFetchIo;

impl FetchIo for GitFetchIo {
    fn attempt(
        &self,
        repo: &Repository,
        target: &RepoTarget,
        opts: &RunOptions,
        left: Duration,
    ) -> Result<BoundedFetch> {
        fetch_refspecs_attempt(
            repo,
            &opts.remote,
            &[PULL_HEAD_REFSPEC],
            target.fetch_timeout,
            left,
            opts.fetch_deadline,
        )
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, delay: Duration) {
        std::thread::sleep(delay);
    }
}

/// [`run`] over an explicit [`FetchIo`].
pub(crate) fn run_with(
    conn: &Connection,
    targets: &[RepoTarget],
    opts: &RunOptions,
    io: &impl FetchIo,
) -> RunSummary {
    let mut summary = RunSummary::default();
    // #351: one budget per run, shared by every repository.
    let mut budget = RetryBudget::default();
    for target in targets {
        match run_repo(conn, target, opts, io, &mut budget, &mut summary) {
            Ok(()) => summary.repos_processed += 1,
            Err(e) => {
                warn!(repo = %target.name, error = %e, "pr-commits: repository skipped; stored values kept");
                summary
                    .failed_repos
                    .push((target.name.clone(), e.to_string()));
            }
        }
    }
    summary
}

/// Fetch `target`'s pull heads, retrying a transient failure (#351).
///
/// Why: one `unexpected EOF` used to cost the repository its fetch, while the
/// collect fetch retried the same error.
/// What: [`retry_transient`] with the default policy. The first attempt gets
/// the whole `opts.fetch_deadline`; each later one gets what the earlier
/// attempts and waits left of it. A retry needs time left after its wait, so
/// an attempt that used up the deadline is final whatever its error says.
/// Test: `pr_commit_list_tests::attempts_and_waits_stay_inside_the_deadline`,
/// `pr_commit_list_tests::an_authentication_error_gets_one_attempt`.
fn fetch_pull_heads(
    repo: &Repository,
    target: &RepoTarget,
    opts: &RunOptions,
    io: &impl FetchIo,
    budget: &mut RetryBudget,
) -> Result<BoundedFetch> {
    let started = io.now();
    let left = || {
        opts.fetch_deadline
            .saturating_sub(io.now().saturating_duration_since(started))
    };
    let (outcome, attempts) = retry_transient(
        || io.attempt(repo, target, opts, left()),
        |outcome| match outcome {
            Ok(BoundedFetch::TimedOut { error } | BoundedFetch::Failed { error }) => {
                Some(error.as_str())
            }
            _ => None,
        },
        RetryPolicy::default(),
        budget,
        |delay| delay < left(),
        |outcome, attempt, delay| {
            if let Ok(BoundedFetch::TimedOut { error } | BoundedFetch::Failed { error }) = outcome {
                warn!(repo = %target.name, %error, attempt, ?delay, "pr-commits: transient fetch failure; retrying");
            }
            io.sleep(delay);
        },
    );
    Ok(match outcome? {
        BoundedFetch::TimedOut { error } => BoundedFetch::TimedOut {
            error: with_attempts(error, attempts),
        },
        BoundedFetch::Failed { error } => BoundedFetch::Failed {
            error: with_attempts(error, attempts),
        },
        other => other,
    })
}

/// [`run`] for one repository. An `Err` means no row of it was written.
fn run_repo(
    conn: &Connection,
    target: &RepoTarget,
    opts: &RunOptions,
    io: &impl FetchIo,
    budget: &mut RetryBudget,
    summary: &mut RunSummary,
) -> Result<()> {
    let repo = Repository::open(&target.path)?;
    // #329: only a successful fetch may downgrade a stored list.
    let mut fetched = false;
    if opts.fetch {
        // #335: bounded by the deadline; a timeout or failure falls back to
        // local refs with one warning naming the repository.
        match fetch_pull_heads(&repo, target, opts, io, budget)? {
            BoundedFetch::Fetched => {
                fetched = true;
                summary.fetch.fetched += 1;
            }
            BoundedFetch::TimedOut { error } => {
                warn!(repo = %target.name, %error, "pr-commits: fetch timed out; using local refs");
                summary.fetch.timed_out += 1;
            }
            BoundedFetch::Failed { error } => {
                warn!(repo = %target.name, %error, "pr-commits: fetch failed; using local refs");
                summary.fetch.failed += 1;
            }
            BoundedFetch::Skipped { reason } => {
                info!(repo = %target.name, %reason, "pr-commits: fetch skipped; using local refs");
                summary.fetch.skipped += 1;
            }
        }
    } else {
        summary.fetch.skipped += 1;
    }
    let shallow = repo.is_shallow();
    let rows = load_pr_rows(conn, &target.slug)?;
    summary.prs_examined += rows.len();
    for pr in &rows {
        let stored = compute_commit_list(&repo, shallow, pr, opts.cap).and_then(|list| {
            if !fetched
                && list.status == CommitListStatus::HeadMissing
                && has_stored_list(conn, pr.id)?
            {
                return Ok(None);
            }
            store_commit_list(conn, pr.id, &list).map(|n| Some((list.status, n)))
        });
        match stored {
            Ok(None) => {
                info!(
                    repo = %target.name,
                    pr = pr.pr_number,
                    "pr-commits: pull ref missing without a fetch; stored list kept"
                );
                summary.lists_kept += 1;
            }
            Ok(Some((status, changed))) => {
                *summary.by_status.entry(status).or_insert(0) += 1;
                summary.rows_changed += changed;
            }
            Err(e) => {
                warn!(
                    repo = %target.name,
                    pr = pr.pr_number,
                    error = %e,
                    "pr-commits: PR skipped; stored values kept"
                );
                summary.failed_prs += 1;
            }
        }
    }
    Ok(())
}

/// Whether row `id` holds a `complete` or `capped` list.
fn has_stored_list(conn: &Connection, id: i64) -> Result<bool> {
    let status: Option<String> = conn.query_row(
        "SELECT pr_commit_list_status FROM pull_requests WHERE id = ?1",
        params![id],
        |r| r.get(0),
    )?;
    Ok(matches!(status.as_deref(), Some("complete" | "capped")))
}

/// Merged PRs of any provider whose `pr_commit_list_status` is still NULL.
///
/// Why: #329 review — a merged PR outside every configured repository (an
/// unconfigured slug, another provider) is never processed, and nothing said
/// so. What: counts rows with `state = 'merged'` or `merged_at` set and a
/// NULL status.
/// Test: `pr_commit_list_tests::unresolved_merged_counts_unprocessed_merged_prs`.
///
/// # Errors
///
/// [`CollectError::Db`] on a query failure.
pub fn count_unresolved_merged(conn: &Connection) -> Result<usize> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pull_requests \
         WHERE (state = 'merged' OR merged_at IS NOT NULL) \
           AND pr_commit_list_status IS NULL",
        [],
        |r| r.get(0),
    )?;
    Ok(usize::try_from(n).unwrap_or(0))
}

/// Mark every merged PR outside `covered` as `no_clone` (#329).
///
/// Why: Architect ruling (option B) — a merged PR whose repository has no
/// configured GitHub clone must not stay NULL, so the residual NULL count of
/// [`count_unresolved_merged`] is 0 after a full run.
/// What: `covered` is the `owner/name` of every configured repository with a
/// clone, compared ignoring case. A merged row is outside it when its
/// provider is not `github` or its repository is not in `covered`. Such a
/// row gets `no_clone` with a NULL list and total, unless it holds a
/// `complete` or `capped` list (kept, counted in `lists_kept`). The write is
/// skipped when the row already holds those values, so a re-run changes 0
/// rows. Run only without `--repo`, after [`run`].
/// Test: `pr_commit_list_tests::no_clone_leaves_no_merged_pr_unresolved`.
///
/// # Errors
///
/// [`CollectError::Db`] or [`CollectError::Json`]; rows already written stay.
pub fn mark_no_clone(
    conn: &Connection,
    covered: &[String],
    summary: &mut RunSummary,
) -> Result<()> {
    let covered: std::collections::HashSet<String> =
        covered.iter().map(|s| s.to_lowercase()).collect();
    let mut stmt = conn.prepare(
        "SELECT id, provider, repository, pr_commit_list_status FROM pull_requests \
         WHERE state = 'merged' OR merged_at IS NOT NULL",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let list = CommitList::without_list(CommitListStatus::NoClone);
    for (id, provider, repository, status) in rows {
        if provider == "github" && covered.contains(&repository.to_lowercase()) {
            continue;
        }
        if matches!(status.as_deref(), Some("complete" | "capped")) {
            summary.lists_kept += 1;
            continue;
        }
        summary.rows_changed += store_commit_list(conn, id, &list)?;
        *summary
            .by_status
            .entry(CommitListStatus::NoClone)
            .or_insert(0) += 1;
    }
    Ok(())
}
