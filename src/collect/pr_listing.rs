//! Per-repository persistence and the incremental watermark for the PR listing
//! (#337).
//!
//! Why: the PR listing stored nothing until every repository of every provider
//! had been listed. A weekly killed by its timeout mid-listing lost every PR
//! row of the run. The listing also re-read every PR of every repository on
//! every run, about 1,050 pages for 104k PRs.
//! What: a provider sends one [`PrBatch`] per repository through the
//! [`PrListing`] it is handed, as soon as that repository's listing ends. The
//! drain in `pr_pipeline` stores each batch in its own transaction with
//! [`store_batch`], together with the repository's new watermark when the
//! listing ended cleanly. [`load_watermarks`] reads them back for the next
//! run, and [`reached_watermark`] / [`next_watermark`] are the stop and
//! advance rules a provider applies to a listing ordered by `updated`
//! descending.
//! Test: `pr_listing_tests` (loaded below).

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rusqlite::params;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::collect::pr_provider::PrProvider;
use crate::core::db::Database;
use crate::core::models::PullRequest;

/// Batches a provider may queue ahead of the drain. Small on purpose: a batch
/// holds a whole repository's rows, and the drain stores them in milliseconds.
pub const PR_BATCH_QUEUE: usize = 4;

/// One repository's listed pull requests, sent as soon as its listing ends.
#[derive(Debug)]
pub struct PrBatch {
    /// [`PrProvider::name`] of the provider that listed the repository.
    pub provider: String,
    /// The repository, spelled as its `pull_requests.repository` rows are.
    pub repository: String,
    /// Every pull request the listing returned for the repository.
    pub prs: Vec<PullRequest>,
    /// The watermark to store once `prs` commit. `Some` only for a listing
    /// that ended cleanly; `None` keeps the stored watermark as it is.
    pub watermark: Option<DateTime<Utc>>,
}

/// The channel and stored watermarks a provider gets for one streamed listing.
///
/// Why: the database lives on the collector's task, and the listing runs on a
/// spawned one. The channel carries each repository's rows back as they are
/// listed; the map carries the watermarks the collector read before spawning.
/// What: cheap to clone; [`Self::send`] never fails the listing.
/// Test: `pr_listing_tests::an_aborted_collect_keeps_every_repo_listed_before_the_abort`.
#[derive(Clone, Debug)]
pub struct PrListing {
    sink: mpsc::Sender<PrBatch>,
    watermarks: HashMap<String, DateTime<Utc>>,
}

impl PrListing {
    /// Wrap `sink` and the `watermarks` (keyed by repository) for one provider.
    pub fn new(sink: mpsc::Sender<PrBatch>, watermarks: HashMap<String, DateTime<Utc>>) -> Self {
        Self { sink, watermarks }
    }

    /// The stored watermark for `repository`, or `None` for a full listing.
    pub fn watermark_for(&self, repository: &str) -> Option<DateTime<Utc>> {
        self.watermarks.get(repository).copied()
    }

    /// Hand `batch` to the drain, waiting while its queue is full.
    ///
    /// A closed channel means the drain is gone (the collect was cancelled),
    /// so there is nothing left to store into; the batch is dropped with a
    /// warning and the listing carries on to its own end.
    pub async fn send(&self, batch: PrBatch) {
        if let Err(e) = self.sink.send(batch).await {
            warn!(
                provider = %e.0.provider,
                repository = %e.0.repository,
                "PR listing drain is gone; batch not stored"
            );
        }
    }
}

/// Read every stored watermark of `provider`, keyed by repository.
///
/// A malformed timestamp is skipped with a warning, so that repository gets a
/// full listing — slower, never wrong.
///
/// # Errors
///
/// Propagates [`crate::core::TgaError::DbError`] on SQL failures.
pub fn load_watermarks(
    db: &Database,
    provider: &str,
) -> crate::core::Result<HashMap<String, DateTime<Utc>>> {
    let conn = db.connection();
    let mut stmt = conn
        .prepare("SELECT repository, listed_through FROM pr_list_watermarks WHERE provider = ?1")?;
    let rows = stmt.query_map(params![provider], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (repository, raw) = row?;
        match DateTime::parse_from_rfc3339(&raw) {
            Ok(ts) => {
                out.insert(repository, ts.with_timezone(&Utc));
            }
            Err(e) => warn!(
                provider,
                repository = %repository,
                listed_through = %raw,
                error = %e,
                "unreadable PR listing watermark; listing this repository in full"
            ),
        }
    }
    Ok(out)
}

/// The watermarks one run lists `provider` from.
///
/// What: empty when `full` is set (`tga collect --full-pr-list`), otherwise
/// [`load_watermarks`]. A read failure logs a warning and returns an empty
/// map, which means a full listing: slower, never missing a row.
pub fn watermarks_for_run(
    db: &Database,
    provider: &str,
    full: bool,
) -> HashMap<String, DateTime<Utc>> {
    if full {
        info!(
            provider,
            "full PR listing requested; stored watermarks ignored"
        );
        return HashMap::new();
    }
    load_watermarks(db, provider).unwrap_or_else(|e| {
        warn!(provider, error = %e, "PR listing watermarks unreadable; listing in full");
        HashMap::new()
    })
}

/// Store one repository's batch, then its watermark, in one transaction.
///
/// Why: #337 criterion 2 — the watermark must never get ahead of the rows. A
/// failed store rolls back both, so the next run lists the repository again
/// from the old watermark.
/// What: stores `batch.prs` through the provider's own `store_pull_requests`
/// (stale-write guard included), upserts `(provider, repository)` in
/// `pr_list_watermarks` when `batch.watermark` is `Some`, and commits.
/// Returns the provider's stored-row count.
/// Test: `pr_listing_tests::a_batch_and_its_watermark_commit_together`.
///
/// # Errors
///
/// Propagates [`crate::core::TgaError::DbError`] on SQL failures; nothing of
/// the batch is kept then.
pub fn store_batch(
    db: &Database,
    provider: &(dyn PrProvider + Send + Sync),
    batch: &PrBatch,
) -> crate::core::Result<usize> {
    // `unchecked_transaction` because this takes `&Database`, the shape
    // `store_pull_requests` needs; the collector holds the only connection.
    let tx = db.connection().unchecked_transaction()?;
    let n = provider.store_pull_requests(db, &batch.prs)?;
    if let Some(wm) = batch.watermark {
        tx.execute(
            "INSERT INTO pr_list_watermarks (provider, repository, listed_through, listed_at) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT(provider, repository) DO UPDATE SET \
               listed_through = excluded.listed_through, listed_at = excluded.listed_at",
            params![
                batch.provider,
                batch.repository,
                wm.to_rfc3339(),
                Utc::now().to_rfc3339()
            ],
        )?;
    }
    tx.commit()?;
    Ok(n)
}

/// Whether a page of a listing ordered by `updated` descending has reached
/// pull requests the last complete listing already saw.
///
/// True when any row on the page was updated strictly before `watermark`;
/// every later page is older still. A row updated exactly at the watermark
/// does not stop the walk, so a same-second update is never skipped.
pub(crate) fn reached_watermark(page: &[PullRequest], watermark: DateTime<Utc>) -> bool {
    page.iter()
        .any(|p| p.updated_at.is_some_and(|u| u < watermark))
}

/// The watermark a repository's walk stores: [`next_watermark`] for a clean
/// walk, `None` (keep the stored one) when an error or rate limit `stopped`
/// it or the page cap `capped` it.
///
/// Why: #337 — a short listing that advanced the watermark would make the
/// next incremental run skip every PR the cut-off pages never returned.
/// Test: `pr_listing_tests::a_stopped_or_capped_walk_never_advances_the_watermark`,
/// `pr_listing_tests::a_rate_limited_incremental_walk_keeps_the_old_watermark`,
/// `pr_listing_tests::a_capped_incremental_walk_keeps_the_old_watermark`.
pub(crate) fn walk_watermark(
    prs: &[PullRequest],
    since: Option<DateTime<Utc>>,
    stopped: bool,
    capped: bool,
) -> Option<DateTime<Utc>> {
    if stopped || capped {
        return None;
    }
    next_watermark(prs, since)
}

/// The watermark a clean listing of `prs` leaves: the newest `updated_at` it
/// saw, never earlier than `previous`. `None` when neither exists.
///
/// Provider timestamps only: a PR updated while the walk ran is newer than
/// every row the walk saw, so the next run still lists it.
pub(crate) fn next_watermark(
    prs: &[PullRequest],
    previous: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    prs.iter()
        .filter_map(|p| p.updated_at)
        .chain(previous)
        .max()
}

#[cfg(test)]
#[path = "pr_listing_tests.rs"]
mod pr_listing_tests;
