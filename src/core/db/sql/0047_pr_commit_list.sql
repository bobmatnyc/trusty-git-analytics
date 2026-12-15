-- Migration v47: each merged pull request's full commit list, read from local
-- git refs (issue #329).
--
-- Why: `commit_shas` holds only GitHub's `merge_commit_sha` (#101), so a
-- squash- or rebase-merged PR has no link to the commits its author wrote.
-- `tga pr-commits` computes the list from `refs/pull/N/head` in the clone,
-- with no GitHub API call.
--
-- Design decisions:
--   * `pr_commit_shas` is a JSON array of SHAs, newest first: the output of
--     `git rev-list H --not M^1`, where M is the merge SHA and H is
--     `refs/pull/N/head` (else M^2 when M has two or more parents).
--   * `pr_commit_list_status` is one of complete, capped, not_merged,
--     head_missing, merge_sha_missing, repo_shallow, no_clone. `no_clone`
--     means no configured GitHub clone to read from (an org-discovered or
--     de-configured repository, or a provider other than GitHub). The precedence between
--     them is documented in `src/collect/pr_commit_list.rs`.
--   * `pr_commit_list_total` is the real list length. For `capped` the list
--     holds the first 2000 SHAs and the total is larger.
--   * Every status except complete and capped stores a NULL list and total.
--   * NULL status means `tga pr-commits` has not processed the row.
--
-- Additive only: three new nullable columns. `commit_shas` and every other
-- column keep their meaning and values.
ALTER TABLE pull_requests ADD COLUMN pr_commit_shas TEXT;
ALTER TABLE pull_requests ADD COLUMN pr_commit_list_status TEXT;
ALTER TABLE pull_requests ADD COLUMN pr_commit_list_total INTEGER;
