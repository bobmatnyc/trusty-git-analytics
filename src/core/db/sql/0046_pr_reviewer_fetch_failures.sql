-- Migration v46: per-PR record of a reviewer fetch that GitHub refused with
-- HTTP 403 or 404 (issue #320).
--
-- Why: a 403 or 404 leaves `pull_requests.reviews_checked_at` unchanged
-- (#245, #314), so the failing pull request was selected again on every run
-- and took one `github.review_fetch_max_prs` slot each time. When the failing
-- pull requests among the newest `cap` candidates numbered at least `cap`, no
-- older candidate was ever fetched. `collect_run_reviewer_faults` (v45) holds
-- per-run counts only, so it cannot say which pull request failed.
--
-- Design decisions:
--   * One row per GitHub pull request whose most recent reviewer fetch
--     answered 403 or 404. `pr_id` is `pull_requests.id`; the GitHub listing
--     upserts in place, so the id is stable across runs. Deleting the pull
--     request deletes the row.
--   * `http_status` is 403 or 404. `failed_at` is the reviewer pass's wall
--     clock, UTC RFC 3339 with milliseconds.
--   * Retry horizon: 10 days. While `cap` > 0 and `--force-refresh-prs` is
--     off, a pull request whose row has `failed_at` later than (now − 10 days)
--     is not selected; from `failed_at` + 10 days on it is selectable again.
--     Both conditions are operator-fixed (token scope, SAML authorisation, a
--     deleted repository or PR), not transient. Weekly runs 6 to 8 days
--     apart: the next run skips the pull request and the run after it is
--     selectable again (when the failing run recorded it within 2 days of its
--     start). Daily runs: skipped for about 10 days, selectable again at the
--     first selection at or after `failed_at` + 10 days; `failed_at` is the
--     reviewer pass's start clock, so at a daily cadence that is the day-10
--     or day-11 run. Not 7 days: weekly runs can be 8 days apart.
--   * A later successful fetch deletes the row. A failure that is retried and
--     fails again rewrites `http_status` and `failed_at`.
--   * A 403 that is a rate limit (rate-limit headers, or a body that names a
--     rate limit, as GitHub's header-less secondary-limit 403 does) writes no
--     row. Every other failure (5xx, 401, 410, transport, parse, no status)
--     and every rate limit write no row and keep retrying every run.
--   * With `cap` = 0 (no cap) the selection ignores this table.
--
-- Additive only: a new table; no existing table, column or row changes, and
-- `reviews_checked_at` keeps its v39 meaning.
CREATE TABLE IF NOT EXISTS pr_reviewer_fetch_failures (
    pr_id       INTEGER PRIMARY KEY,
    http_status INTEGER NOT NULL,
    failed_at   TEXT    NOT NULL,
    FOREIGN KEY (pr_id) REFERENCES pull_requests(id) ON DELETE CASCADE
);
