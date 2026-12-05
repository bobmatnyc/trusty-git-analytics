Added
- `collect_run_reviewer_faults` table (migration v45): one row per `tga collect` run with `started_at`, `finished_at`, `reviewer_pass_ran` and the reviewer-fetch counts `failed_403`, `failed_404` and `failed_other`. The counts are NULL when no reviewer pass ran and 0 when it ran clean. The row is written when the run ends in error too; a `--dry-run` writes none (#314).
