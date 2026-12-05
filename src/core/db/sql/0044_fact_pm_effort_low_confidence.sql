-- Migration v44: low-confidence flag on fact_pm_effort (issue #310).
--
-- Owner ruling (cto-reports #408 Q6, option A): a ticket with no story
-- points or no description is scored from the signals it has, not deferred,
-- and carries a persisted flag that reports can filter on. The v1 formula
-- (migration v27) already scores such tickets — a missing input only drops
-- its own term — so this migration adds the flag and nothing else. No score,
-- bucket or `formula_version` changes.
--
-- Design decisions:
--   * `low_confidence` is 1 when the row is SCORED and `inputs_present`
--     lacks STORY_POINTS or lacks DESCRIPTION; 0 otherwise, including every
--     DEFERRED_RECENT row (no score, so no confidence to qualify). The rule
--     is `PmEffortScore::is_low_confidence` in `core::pm_effort`.
--   * Existing rows are filled in here from their stored `score_status` and
--     `inputs_present`, so a database upgraded without a re-run of
--     `tga backfill pm-effort` is filterable at once. The next backfill
--     rewrites the same value.
--   * Nullable, no default: an older tga's `INSERT OR REPLACE` never names
--     the column and still succeeds. NULL therefore means "written by a
--     binary older than v44"; the next backfill fills it in.
--   * No index: the table holds one row per meaningful ticket, and reports
--     filter it together with `score_status`, which is indexed.
--
-- Additive only: no existing column is modified and no row is removed.
ALTER TABLE fact_pm_effort ADD COLUMN low_confidence INTEGER;

UPDATE fact_pm_effort
   SET low_confidence = CASE
       WHEN score_status = 'SCORED'
        AND (instr(inputs_present, 'STORY_POINTS') = 0
             OR instr(inputs_present, 'DESCRIPTION') = 0)
       THEN 1
       ELSE 0
   END;
