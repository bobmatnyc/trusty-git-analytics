Added
- `tga jira sync` now also stores the JIRA reporter's `accountType` (`atlassian`, `app` or `customer`) in the new `work_items.reporter_account_type` column (migration v43). A payload without the field stores NULL; a later sync or `tga collect` that carries no account type keeps the stored value. No other reporter field is stored.
- `tga backfill pm-work` treats a reporter whose account type is `app` as a bot, so JIRA automation accounts are excluded as `AUTO_GENERATED` or `BOT_FILED` even though their opaque account id matches no name pattern. Name patterns still apply when the account type is NULL or any other value.

Changed
- `tga jira sync` now updates an existing work item in place instead of replacing the row, so a sync whose payload carries no project no longer erases the stored `project`.
