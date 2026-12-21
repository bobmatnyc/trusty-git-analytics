//! The pinned classification of every declared-`TEXT` column in tga's schema.
//!
//! Why: #5218 — "no file content, diffs, patches, hunks, or blobs" is a claim
//! about column TYPES, and it stays true while a free-text column quietly
//! accumulates whatever a human pasted into a commit message or a ticket
//! title. A reviewer needs those columns named, and the naming has to survive
//! the next migration: an inventory written once goes stale silently, so
//! `tests::every_text_column_is_classified` fails the build when a migration
//! adds a `TEXT` column nobody put in one of these three lists.
//! What: [`FREE_TEXT`], [`EMBEDDED_PAYLOAD`], and [`CONSTRAINED`] partition the
//! schema's `TEXT` columns; [`classify`] resolves one `table.column` against
//! them.
//! Test: `core::inspect::tests::every_text_column_is_classified`,
//! `core::inspect::tests::text_class_lists_are_disjoint`.

use serde::Serialize;

/// How constrained the text in a `TEXT` column is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TextClass {
    /// Unconstrained prose a human or an upstream system typed. Nothing in the
    /// schema stops a pasted code snippet from landing here, so `tga inspect
    /// attest` scans these columns at runtime rather than reasoning from the
    /// migration files.
    FreeText,
    /// A serialized upstream payload. Today's writer puts a known, snippet-free
    /// shape in it, but the column's declared type does not constrain a future
    /// writer, so it is scanned at runtime alongside the free-text columns.
    EmbeddedPayload,
    /// An identifier, enumerated value, timestamp, or JSON array of
    /// identifiers — a shape the writer controls end to end.
    Constrained,
    /// A `TEXT` column none of the three lists names. Reported rather than
    /// assumed harmless; the coverage test fails on one in tga's own schema.
    Unclassified,
}

impl TextClass {
    /// Whether `tga inspect attest` scans this column's live contents.
    ///
    /// An unclassified column is scanned too — the safe reading of "nobody has
    /// said what goes in here" is that anything might.
    pub fn is_scanned(self) -> bool {
        !matches!(self, TextClass::Constrained)
    }
}

/// Free-text columns — the inventory a reviewer is owed by name.
///
/// `commits.message` is the highest-exposure entry: it holds the full commit
/// subject and body, which is where a pasted stack trace or code fragment
/// realistically ends up.
pub const FREE_TEXT: &[&str] = &[
    // Sprint/iteration display name, typed by whoever created the iteration.
    "azdo_iterations.name",
    // Justification a human typed when hand-labelling a commit.
    "classification_overrides.notes",
    // Full commit subject + body.
    "commits.message",
    "linear_issues.title",
    // #190: names a human typed for a cycle, label, milestone or project.
    "linear_cycles.name",
    "linear_labels.name",
    "linear_milestones.name",
    "linear_projects.name",
    // #272: the title Linear shows for an attachment (often a PR title).
    "linear_issue_attachments.title",
    "pull_requests.title",
    // Comma-separated labels, typed upstream.
    "work_items.tags",
    "work_items.title",
];

/// Serialized upstream payloads.
///
/// `work_items.raw_json` and, since #190, `linear_issues.raw_json` and the
/// six reference-entity `raw_json` columns. For Linear each holds a GraphQL
/// node. Since #190 step 3 the issue selection
/// (`collect::linear::issue::ISSUE_FIELDS`) includes the ticket
/// `description`, so a Linear issue node carries ticket prose the way a JIRA
/// payload always has; the reference-entity selections
/// (`collect::linear::entities::queries`) still have no description field.
/// What a column holds is a property of the writer, not of the column, which
/// is why the attestation reads the column instead of citing the migration.
pub const EMBEDDED_PAYLOAD: &[&str] = &[
    "linear_cycles.raw_json",
    "linear_issues.raw_json",
    "linear_labels.raw_json",
    "linear_milestones.raw_json",
    "linear_projects.raw_json",
    "linear_teams.raw_json",
    "linear_users.raw_json",
    "work_items.raw_json",
];

/// Every remaining `TEXT` column: identifiers, enumerated values, timestamps,
/// and JSON arrays of identifiers.
pub const CONSTRAINED: &[&str] = &[
    "authors.canonical_name",
    "authors.canonical_email",
    "authors.aliases",
    "azdo_iterations.id",
    "azdo_iterations.project",
    "azdo_iterations.path",
    "azdo_iterations.start_date",
    "azdo_iterations.finish_date",
    "azdo_iterations.time_frame",
    "azdo_iterations.fetched_at",
    "classification_overrides.commit_sha",
    "classification_overrides.repo_path",
    "classification_overrides.work_type",
    "classification_overrides.change_type",
    "classification_overrides.created_at",
    "classifications.category",
    "classifications.subcategory",
    "classifications.ticket_id",
    "classifications.method",
    "classifications.top_level_category",
    // #314 (migration v45): UTC ISO-8601 run timestamps.
    "collect_run_reviewer_faults.started_at",
    "collect_run_reviewer_faults.finished_at",
    "collection_runs.repo_name",
    "collection_runs.collected_at",
    "commit_work_items.commit_sha",
    "commit_work_items.work_item_id",
    "commit_work_items.work_item_source",
    "commits.sha",
    "commits.author_name",
    "commits.author_email",
    "commits.timestamp",
    "commits.repository",
    "commits.ticket_id",
    "commits.ai_tool",
    "commits.agentic_mode",
    // #4418: one of 'trailer' / 'message' / 'email', or NULL. The writer is
    // `MarkerScope::as_str`, so the value set is closed in code.
    "commits.ai_detection_method",
    "deployment_failures.deploy_id",
    "deployment_failures.failure_commit_sha",
    "deployment_failures.recovery_commit_sha",
    "effort_percentile_thresholds.dataset",
    "fact_commit_effort.sha",
    "fact_commit_effort.repository",
    "fact_commit_effort.size",
    "fact_commit_effort.formula_version",
    "fact_commit_reachability.commit_sha",
    "fact_commit_reachability.reachable_from_tags",
    "fact_commit_reachability.release_branches",
    "fact_deployments.deploy_id",
    "fact_deployments.repo",
    "fact_deployments.environment",
    "fact_deployments.status",
    "fact_deployments.git_sha",
    "fact_deployments.git_tag",
    "fact_deployments.source",
    "fact_incidents.incident_id",
    "fact_incidents.source",
    "fact_incidents.severity",
    "fact_incidents.triggering_deploy",
    "fact_incidents.repo",
    "fact_incidents.jira_ticket",
    "fact_jira_comment_detail.ticket_key",
    "fact_jira_comment_detail.comment_id",
    "fact_jira_comment_detail.project_key",
    "fact_jira_comment_detail.author",
    "fact_jira_comment_detail.created_at",
    // #190 step 6: Linear state transitions and comment metadata (migration
    // v36). No comment body is stored; names as for linear_issues.
    "fact_linear_comment_detail.comment_id",
    "fact_linear_comment_detail.issue_id",
    "fact_linear_comment_detail.identifier",
    "fact_linear_comment_detail.team_key",
    "fact_linear_comment_detail.parent_id",
    "fact_linear_comment_detail.author_id",
    "fact_linear_comment_detail.author_name",
    "fact_linear_comment_detail.created_at",
    "fact_linear_comment_detail.updated_at",
    "fact_linear_transitions.history_id",
    "fact_linear_transitions.issue_id",
    "fact_linear_transitions.identifier",
    "fact_linear_transitions.team_key",
    "fact_linear_transitions.from_state",
    "fact_linear_transitions.from_state_type",
    "fact_linear_transitions.to_state",
    // #252: Notion activity events and cursor (migration v40). No page or
    // comment text is stored; names as for linear_issues.
    "fact_notion_activity.event_id",
    "fact_notion_activity.kind",
    "fact_notion_activity.page_id",
    "fact_notion_activity.workspace_id",
    "fact_notion_activity.actor_id",
    "fact_notion_activity.actor_email",
    "fact_notion_activity.actor_name",
    "fact_notion_activity.occurred_at",
    "fact_notion_activity.synced_at",
    "notion_sync_cursor.workspace_id",
    "notion_sync_cursor.last_edited_watermark",
    "notion_sync_cursor.synced_at",
    "fact_linear_transitions.to_state_type",
    "fact_linear_transitions.actor_id",
    "fact_linear_transitions.actor_name",
    "fact_linear_transitions.transitioned_at",
    "fact_pm_effort.work_item_id",
    "fact_pm_effort.work_item_source",
    "fact_pm_effort.pm_name",
    "fact_pm_effort.week_key",
    "fact_pm_effort.effort_bucket",
    "fact_pm_effort.score_status",
    "fact_pm_effort.inputs_present",
    "fact_pm_effort.formula_version",
    "fact_pm_work.work_item_id",
    "fact_pm_work.work_item_source",
    "fact_pm_work.pm_name",
    "fact_pm_work.week_key",
    "fact_pm_work.exclusion_reason",
    "fact_pm_work.formula_version",
    "fact_ticket_transitions.ticket_key",
    "fact_ticket_transitions.project_key",
    "fact_ticket_transitions.from_status",
    "fact_ticket_transitions.to_status",
    "fact_ticket_transitions.transitioned_at",
    "fact_ticket_transitions.author",
    "fact_weekly_engineer.author_email",
    "fact_weekly_engineer.repository",
    "fact_weekly_engineer.formula_version",
    "fact_weekly_quality.author_email",
    "fact_weekly_quality.repository",
    "fact_weekly_quality.formula_version",
    "files.path",
    "files.change_type",
    "jira_sync_cursor.project_key",
    "jira_sync_cursor.last_synced_at",
    "jira_sync_cursor.last_run_at",
    "linear_issues.identifier",
    "linear_issues.state",
    "linear_issues.team",
    "linear_issues.team_key",
    "linear_issues.assignee",
    "linear_issues.url",
    "linear_issues.fetched_at",
    // #7139: lifecycle timestamps (migration v30).
    "linear_issues.created_at",
    "linear_issues.updated_at",
    "linear_issues.started_at",
    "linear_issues.completed_at",
    "linear_issues.canceled_at",
    // #190: issue fields from the Linear API (migration v33). Ids and
    // timestamps come from Linear, not from tga, so they are scanned too.
    "linear_issues.linear_id",
    "linear_issues.state_type",
    "linear_issues.team_id",
    "linear_issues.project_id",
    "linear_issues.cycle_id",
    "linear_issues.parent_id",
    "linear_issues.label_ids",
    "linear_issues.label_names",
    "linear_issues.due_date",
    "linear_issues.assignee_id",
    "linear_issues.assignee_name",
    "linear_issues.assignee_email",
    "linear_issues.creator_id",
    "linear_issues.archived_at",
    // #190: reference-entity ids, enumerated values and timestamps from the
    // Linear API (migration v34); team and user names as for linear_issues.
    "linear_teams.id",
    "linear_teams.key",
    "linear_teams.name",
    "linear_teams.timezone",
    "linear_teams.issue_estimation_type",
    "linear_teams.created_at",
    "linear_teams.updated_at",
    "linear_teams.archived_at",
    "linear_teams.fetched_at",
    "linear_teams.removed_at",
    "linear_users.id",
    "linear_users.name",
    "linear_users.display_name",
    "linear_users.email",
    "linear_users.created_at",
    "linear_users.updated_at",
    "linear_users.archived_at",
    "linear_users.fetched_at",
    "linear_users.removed_at",
    "linear_labels.id",
    "linear_labels.color",
    "linear_labels.parent_id",
    "linear_labels.team_id",
    "linear_labels.created_at",
    "linear_labels.updated_at",
    "linear_labels.archived_at",
    "linear_labels.fetched_at",
    "linear_labels.removed_at",
    "linear_projects.id",
    "linear_projects.slug_id",
    "linear_projects.url",
    "linear_projects.state",
    "linear_projects.status_name",
    "linear_projects.status_type",
    "linear_projects.start_date",
    "linear_projects.target_date",
    "linear_projects.started_at",
    "linear_projects.completed_at",
    "linear_projects.canceled_at",
    "linear_projects.lead_id",
    "linear_projects.team_ids",
    "linear_projects.created_at",
    "linear_projects.updated_at",
    "linear_projects.archived_at",
    "linear_projects.fetched_at",
    "linear_projects.removed_at",
    "linear_milestones.id",
    "linear_milestones.project_id",
    "linear_milestones.target_date",
    "linear_milestones.created_at",
    "linear_milestones.updated_at",
    "linear_milestones.archived_at",
    "linear_milestones.fetched_at",
    "linear_milestones.removed_at",
    "linear_cycles.id",
    "linear_cycles.team_id",
    "linear_cycles.starts_at",
    "linear_cycles.ends_at",
    "linear_cycles.completed_at",
    "linear_cycles.created_at",
    "linear_cycles.updated_at",
    "linear_cycles.archived_at",
    "linear_cycles.fetched_at",
    "linear_cycles.removed_at",
    "linear_entity_sync_state.entity",
    "linear_entity_sync_state.max_updated_at",
    "linear_entity_sync_state.last_run_at",
    "linear_issue_activity_state.issue_id",
    "linear_issue_activity_state.history_for",
    "linear_issue_activity_state.history_synced_at",
    "linear_issue_activity_state.comments_for",
    "linear_issue_activity_state.comments_synced_at",
    "linear_issue_activity_state.missing_for",
    "linear_issue_activity_state.missing_at",
    "linear_sync_cursor.team_key",
    "linear_sync_cursor.last_synced_at",
    "linear_sync_cursor.last_run_at",
    // #190: the incremental comments cursor (migration v37).
    "linear_comment_cursor.team_key",
    "linear_comment_cursor.cursor_updated_at",
    "linear_comment_cursor.last_run_at",
    // #190: issues the next comments walk reads in full (migration v38).
    "linear_comment_due.issue_id",
    "linear_comment_due.team_key",
    "linear_comment_due.reason",
    "linear_comment_due.queued_at",
    // #111: LLM-tier token accounting; every value is written by tga.
    "llm_usage.commit_sha",
    "llm_usage.provider",
    "llm_usage.model",
    "llm_usage.outcome",
    "llm_usage.run_started_at",
    "llm_usage.text_mode",
    "pr_reviewers.provider",
    "pr_reviewers.reviewer_id",
    "pr_reviewers.display_name",
    "pr_reviewers.review_state",
    "pr_reviewers.submitted_at",
    "pull_requests.author",
    "pull_requests.state",
    "pull_requests.created_at",
    "pull_requests.merged_at",
    "pull_requests.commit_shas",
    "pull_requests.provider",
    "pull_requests.repository",
    "pull_requests.fetched_at",
    "pull_requests.head_ref",
    "pull_requests.body_ticket_id",
    // #245: RFC3339 timestamps written by the GitHub listing / reviewer pass.
    "pull_requests.updated_at",
    "pull_requests.reviews_checked_at",
    // #329 (migration v47): a JSON array of SHAs, as `commit_shas`, and a
    // seven-value status enum.
    "pull_requests.pr_commit_shas",
    "pull_requests.pr_commit_list_status",
    // #337 (migration v48): provider name, `owner/repo` slug, timestamps.
    "pr_list_watermarks.provider",
    "pr_list_watermarks.repository",
    "pr_list_watermarks.listed_through",
    "pr_list_watermarks.listed_at",
    // #320 (migration v46): the reviewer pass's wall clock at a 403/404.
    "pr_reviewer_fetch_failures.failed_at",
    "repo_walk_state.repository",
    "repo_walk_state.head_sha",
    "repo_walk_state.head_ref",
    "repo_walk_state.tips_digest",
    "repo_walk_state.walk_scope",
    "repo_walk_state.walked_at",
    "repository_analysis_status.repo_name",
    "repository_analysis_status.last_analyzed_at",
    "schema_migrations.name",
    "schema_migrations.applied_at",
    "work_items.id",
    "work_items.source",
    "work_items.status",
    "work_items.item_type",
    "work_items.project",
    "work_items.url",
    "work_items.fetched_at",
    // D3t: JIRA's enumerated `accountType` (`atlassian`, `app`, `customer`).
    "work_items.reporter_account_type",
    // #190 step 3: the provider's stable item id (a Linear issue UUID).
    "work_items.stable_id",
    // #272 (migration v41): Linear attachment ids and links, and the
    // PR-to-work-item link keys.
    "linear_issue_attachments.issue_id",
    "linear_issue_attachments.url",
    "linear_issue_attachments.source_type",
    "pr_work_items.provider",
    "pr_work_items.repository",
    "pr_work_items.work_item_id",
    "pr_work_items.work_item_source",
    "pr_work_items.source",
    // #272 (migration v42): closed Linear issues per developer per ISO week.
    // The developer name is a canonical author name or a Linear user name,
    // classified like `authors.canonical_name` and `linear_users.name`; the
    // keys column is a JSON array of issue identifiers.
    "fact_linear_closed_weekly.developer_name",
    "fact_linear_closed_weekly.team_key",
    "fact_linear_closed_weekly.iso_week",
    "fact_linear_closed_weekly.week_start",
    "fact_linear_closed_weekly.closed_issue_keys",
];

/// Resolve one `table.column` against the three inventories.
///
/// Why: the schema reader and the attestation must agree on a column's class,
/// and a second copy of the lookup is a second thing to keep in step.
/// What: linear scan of [`FREE_TEXT`], then [`EMBEDDED_PAYLOAD`], then
/// [`CONSTRAINED`]; anything else is [`TextClass::Unclassified`]. The lists
/// hold ~140 entries and a caller runs this once per column, so a scan costs
/// less than building a map.
/// Test: `core::inspect::tests::every_text_column_is_classified`.
pub fn classify(table: &str, column: &str) -> TextClass {
    let key = format!("{table}.{column}");
    if FREE_TEXT.contains(&key.as_str()) {
        TextClass::FreeText
    } else if EMBEDDED_PAYLOAD.contains(&key.as_str()) {
        TextClass::EmbeddedPayload
    } else if CONSTRAINED.contains(&key.as_str()) {
        TextClass::Constrained
    } else {
        TextClass::Unclassified
    }
}
