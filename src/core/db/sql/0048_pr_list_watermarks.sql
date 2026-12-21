-- Migration v48: per-repository watermark for the incremental PR listing
-- (issue #337).
--
-- Why: `tga collect` listed every pull request of every repository on every
-- run (`state=all`, about 1,050 pages for 104k PRs, 22-36 min per weekly).
-- The listing is now ordered by `updated` descending and stops at the first
-- page that reaches pull requests older than the repository's last complete
-- listing. This table remembers where that listing ended.
--
-- Design decisions:
--   * One row per `(provider, repository)`, in the same spelling the
--     `pull_requests` rows of that repository carry.
--   * `listed_through` is the newest provider-side `updated_at` the last
--     complete listing saw (RFC 3339). Provider clocks only, so local clock
--     skew cannot move it past an unlisted update.
--   * `listed_at` is the local time the row was written (RFC 3339).
--   * A row is written in the same transaction as that repository's
--     `pull_requests` rows, and only for a listing that ended cleanly (no
--     HTTP error, no rate limit, no page cap). A listing that stopped early
--     leaves the previous watermark in place.
--   * `tga collect --full-pr-list` ignores the table for one run and
--     rewrites it from the full listing.
--
-- Additive only: a new table. No existing table or column changes.
CREATE TABLE IF NOT EXISTS pr_list_watermarks (
    provider       TEXT NOT NULL,
    repository     TEXT NOT NULL,
    listed_through TEXT NOT NULL,
    listed_at      TEXT NOT NULL,
    PRIMARY KEY (provider, repository)
);
