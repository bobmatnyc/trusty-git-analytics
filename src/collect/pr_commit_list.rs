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
//!    clone data, so it is decided first.
//! 2. `repo_shallow` — the clone is shallow. History is cut, so a merge SHA
//!    may look missing and any list may be truncated; no list is stored.
//! 3. `merge_sha_missing` — `commit_shas` does not hold exactly one valid SHA,
//!    or that SHA is not a commit in the clone.
//! 4. `head_missing` — no `refs/pull/N/head`, and the merge commit has fewer
//!    than two parents (no `M^2` to fall back on).
//! 5. `capped` — `git rev-list H --not M^1` yields more than the cap; the
//!    first `cap` SHAs are stored and `total` is the real count.
//! 6. `complete` — otherwise; the whole list is stored.
//!
//! Statuses 1 to 4 store a NULL list and a NULL total.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use git2::{ErrorCode, Oid, Repository, Sort};
use rusqlite::{params, Connection};
use tracing::{info, warn};

use crate::collect::collector::FetchOutcome;
use crate::collect::errors::{CollectError, Result};
use crate::collect::git::fetch::fetch_refspecs;

/// Most SHAs stored for one PR; a longer list is stored `capped`.
pub const PR_COMMIT_LIST_CAP: usize = 2000;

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
}

impl CommitListStatus {
    /// Every status, in the order the summary prints them.
    pub const ALL: [CommitListStatus; 6] = [
        Self::Complete,
        Self::Capped,
        Self::NotMerged,
        Self::HeadMissing,
        Self::MergeShaMissing,
        Self::RepoShallow,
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
    /// Connect and socket timeout for the fetch; `None` keeps libgit2's.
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
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            fetch: true,
            remote: "origin".to_string(),
            cap: PR_COMMIT_LIST_CAP,
        }
    }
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
}

impl RunSummary {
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
        format!(
            "pr-commits: {} repo(s), {} PR(s): {statuses}; {} row(s) changed; \
             {} PR(s) failed; {} repo(s) failed",
            self.repos_processed,
            self.prs_examined,
            self.rows_changed,
            self.failed_prs,
            self.failed_repos.len()
        )
    }
}

/// Compute and store commit lists for every PR of every target.
///
/// Why: #329 — a weekly job needs the lists for a repo subset, and one bad
/// repository or PR must not stop the rest.
/// What: per target, opens the clone, fetches [`PULL_HEAD_REFSPEC`] when
/// `opts.fetch` (a failed fetch fails the repository, so stale refs never
/// downgrade stored lists; a remote that does not exist is skipped and local
/// refs are used), reads `is_shallow()` once, then computes and stores each
/// PR. A repository failure is logged with `warn!`, recorded in
/// `failed_repos`, and its rows are not touched. A PR failure is logged with
/// `warn!`, counted in `failed_prs`, and its row keeps its prior values.
/// Test: `pr_commit_list_tests::a_failed_repo_keeps_prior_values_and_others_run`,
/// `pr_commit_list_tests::a_failed_write_keeps_prior_values_and_others_run`,
/// `pr_commit_list_tests::a_rerun_with_unchanged_refs_changes_no_rows`.
pub fn run(conn: &Connection, targets: &[RepoTarget], opts: &RunOptions) -> RunSummary {
    let mut summary = RunSummary::default();
    for target in targets {
        match run_repo(conn, target, opts, &mut summary) {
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

/// [`run`] for one repository. An `Err` means no row of it was written.
fn run_repo(
    conn: &Connection,
    target: &RepoTarget,
    opts: &RunOptions,
    summary: &mut RunSummary,
) -> Result<()> {
    let repo = Repository::open(&target.path)?;
    if opts.fetch {
        match fetch_refspecs(
            &repo,
            &opts.remote,
            &[PULL_HEAD_REFSPEC],
            target.fetch_timeout,
        )? {
            FetchOutcome::Failed { remote, error } => {
                return Err(CollectError::FetchFailed { remote, error });
            }
            FetchOutcome::Skipped { reason } => {
                info!(repo = %target.name, %reason, "pr-commits: fetch skipped; using local refs");
            }
            _ => {}
        }
    }
    let shallow = repo.is_shallow();
    let rows = load_pr_rows(conn, &target.slug)?;
    summary.prs_examined += rows.len();
    for pr in &rows {
        let stored = compute_commit_list(&repo, shallow, pr, opts.cap)
            .and_then(|list| store_commit_list(conn, pr.id, &list).map(|n| (list.status, n)));
        match stored {
            Ok((status, changed)) => {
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
