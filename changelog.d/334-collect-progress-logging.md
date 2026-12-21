Added

- `tga collect` now logs `collect phase started`, `collect phase progress` and `collect phase ended` info lines for the PR fetch (`pr-fetch`, `github-pr-list`) and the GitHub reviewer pass (`github-reviewers`). A progress line names the phase, the repository in flight, done/total and elapsed seconds. It prints every `github.progress_log_every` items (default 25; `0` turns the count lines off) and at least every 60 s. A phase that stops early logs its end as `cut_short` (#334).
