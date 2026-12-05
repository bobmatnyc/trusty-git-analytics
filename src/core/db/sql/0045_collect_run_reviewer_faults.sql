-- Migration v45: per-run reviewer-fetch fault counts (issue #314).
--
-- Owner ruling ("403 non-fatal + dropped-fetch count now", agreed with
-- cto-reports): a reviewer-fetch HTTP 403 no longer fails `tga collect`. It
-- is a named warning, and the 403'd pull request keeps its
-- `reviews_checked_at`, so the next run selects it again. A demoted failure
-- needs a persisted count, or a run that drops thousands of fetches reads as
-- clean afterwards (#146).
--
-- Design decisions:
--   * One row per `tga collect` invocation (also `tga audit`'s collect step),
--     keyed by `run_id`. `collection_runs` is per (repo, ISO week) and is
--     rewritten by INSERT OR REPLACE, so it cannot hold a per-run record.
--   * The row is inserted when the run starts and finished when it returns,
--     on success and on error. A row with NULL `finished_at` is a run that
--     died before it returned. A dry run writes no row.
--   * `started_at` / `finished_at` are UTC ISO-8601 (RFC 3339, millisecond
--     precision, `Z` suffix).
--   * `reviewer_pass_ran` is 1 when the GitHub reviewer pass ran, else 0.
--     The three counts are NULL when it did not run (no GitHub provider,
--     `fetch_pr_reviews` off, the run failed before the pass, or the pass
--     failed before it could fetch: candidate query or client init) and 0
--     when it ran clean, including a pass that selected no pull request.
--   * `failed_403` and `failed_404` count fetches GitHub answered with that
--     status (both non-fatal). `failed_other` counts every other failed fetch
--     — 5xx after retries, 401, 410, transport and parse errors, and failures
--     with no HTTP status — each of which still fails the reviewer stage.
--     Rate-limited pull requests are not counted here (#6553).
--
-- Additive only: a new table; no existing table, column or row changes.
CREATE TABLE IF NOT EXISTS collect_run_reviewer_faults (
    run_id            INTEGER PRIMARY KEY,
    started_at        TEXT    NOT NULL,
    finished_at       TEXT,
    reviewer_pass_ran INTEGER NOT NULL DEFAULT 0,
    failed_403        INTEGER,
    failed_404        INTEGER,
    failed_other      INTEGER
);
