//! Project a `tga jira sync` ticket into one `work_items` row.
//!
//! Why: the PM effort scorer (`tga backfill pm-effort`) and its gate
//! (`tga backfill pm-work`) read JIRA tickets from `work_items`. Before this
//! module, JIRA rows reached that table only through `tga collect`, and only
//! for tickets a commit message named, with a payload too thin to carry story
//! points, the parent link or the creation date. `tga jira sync` already
//! reads every ticket in scope, so it writes the row in the same run.
//!
//! What: [`search_fields`] is the explicit field list the sync asks JIRA
//! for. [`JiraWorkItemFields`] holds what the search returned for those
//! fields, and [`work_item_row`] turns it into a [`WorkItemRow`] whose
//! `raw_json` is `{key, fields: {...}}`, the shape both payload extractors
//! read (`core::pm_effort::extract`, `core::pm_work::extract`).
//!
//! `raw_json` is built from an allowlist, never by copying the response.
//! Owner ruling D3k: it stores the description as plain text and the
//! reporter as its opaque account id only. No display name, email,
//! assignee or creator reaches it, even when the server returns them.
//!
//! Test: `tests` below; the sync-level tests live in
//! `commands::jira::tests::work_items_e2e`.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use crate::collect::jira::model::{ChangelogApiFields, ChangelogIssue};
use crate::core::db::work_items::{upsert_work_item, WorkItemRow};
use crate::core::pm_effort::thresholds::STORY_POINT_FIELD_IDS;

/// `work_items.source` for every row this module builds.
pub const WORK_ITEM_SOURCE: &str = "jira";

/// Ticket fields requested for `work_items`, on top of the `project` and
/// `updated` fields the changelog walk already needs. The story-point
/// custom-field IDs are appended by [`search_fields`].
const WORK_ITEM_FIELDS: &[&str] = &[
    "summary",
    "issuetype",
    "status",
    "created",
    "parent",
    "description",
    "reporter",
];

/// The explicit `fields` list for the sync's `search/jql` request.
///
/// Why: an explicit list keeps the response, and so the stored payload,
/// to what the scorer reads. `*all` would return assignee, creator and
/// every other person field.
/// What: `project`, `updated`, then [`WORK_ITEM_FIELDS`], then the
/// story-point custom-field IDs the effort extractor knows
/// ([`STORY_POINT_FIELD_IDS`]). JIRA ignores an ID the instance lacks.
/// Test: `search_fields_is_an_explicit_list_with_no_assignee_or_creator`.
#[must_use]
pub fn search_fields() -> Vec<String> {
    ["project", "updated"]
        .iter()
        .chain(WORK_ITEM_FIELDS)
        .chain(STORY_POINT_FIELD_IDS)
        .map(|f| (*f).to_string())
        .collect()
}

/// What one search result carried for the `work_items` projection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct JiraWorkItemFields {
    /// `fields.summary`, stored as `work_items.title`.
    pub summary: Option<String>,
    /// `fields.status.name`.
    pub status: Option<String>,
    /// `fields.issuetype.name`.
    pub issue_type: Option<String>,
    /// `fields.created`, verbatim as JIRA sent it.
    pub created: Option<String>,
    /// `fields.parent.key`.
    pub parent_key: Option<String>,
    /// `fields.description` flattened to plain text, without ADF mention
    /// nodes (they carry a display name). `None` when absent or empty.
    pub description: Option<String>,
    /// `fields.reporter.accountId`, the opaque account id only.
    pub reporter_account_id: Option<String>,
    /// Story-point values keyed by custom-field ID. Only IDs in
    /// [`STORY_POINT_FIELD_IDS`] with a number or string value.
    pub story_points: BTreeMap<String, Value>,
}

impl JiraWorkItemFields {
    /// Take the projection fields out of one wire-form `fields` object.
    pub(crate) fn from_api(fields: &mut ChangelogApiFields) -> Self {
        let story_points = STORY_POINT_FIELD_IDS
            .iter()
            .filter_map(|id| {
                let value = fields.extra.remove(*id)?;
                matches!(value, Value::Number(_) | Value::String(_))
                    .then(|| ((*id).to_string(), value))
            })
            .collect();
        Self {
            summary: fields.summary.take(),
            status: fields.status.take().map(|s| s.name),
            issue_type: fields.issue_type.take().map(|t| t.name),
            created: fields.created.take(),
            parent_key: fields.parent.take().map(|p| p.key),
            description: fields
                .description
                .take()
                .map(without_mentions)
                .as_ref()
                .and_then(crate::core::pm_work::extract::description_text)
                .map(|d| d.trim().to_string())
                .filter(|d| !d.is_empty()),
            reporter_account_id: fields
                .reporter
                .take()
                .and_then(|r| r.account_id)
                .filter(|id| !id.trim().is_empty()),
            story_points,
        }
    }
}

/// `value` with every ADF `mention` node removed.
///
/// A mention node keeps the mentioned user's display name in `attrs.text`,
/// which the ADF flattener would otherwise copy into the description.
fn without_mentions(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .filter(|n| n.get("type").and_then(Value::as_str) != Some("mention"))
                .map(without_mentions)
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| (k, without_mentions(v)))
                .collect(),
        ),
        other => other,
    }
}

/// The `raw_json` payload for one ticket: `{key, fields: {...}}`.
///
/// Why: the shape matches what `JiraClient` search responses look like, so
/// the extractors read it with no JIRA-sync special case.
/// What: `issuetype` and `status` as `{name}`, `created` verbatim, `parent`
/// as `{key}`, `description` as a plain-text string, `reporter` as the bare
/// account-id string (the form `pm_work::extract` reads as the reporter and
/// so as `pm_name`), and each story-point ID with its value. An absent field
/// is left out rather than written as null.
/// Test: `raw_json_round_trips_through_both_extractors`,
/// `raw_json_stores_only_the_reporter_account_id`.
#[must_use]
pub fn raw_json(key: &str, f: &JiraWorkItemFields) -> Value {
    let mut fields = Map::new();
    if let Some(t) = &f.issue_type {
        fields.insert("issuetype".into(), json!({ "name": t }));
    }
    if let Some(s) = &f.status {
        fields.insert("status".into(), json!({ "name": s }));
    }
    if let Some(c) = &f.created {
        fields.insert("created".into(), json!(c));
    }
    if let Some(p) = &f.parent_key {
        fields.insert("parent".into(), json!({ "key": p }));
    }
    if let Some(d) = &f.description {
        fields.insert("description".into(), json!(d));
    }
    if let Some(id) = &f.reporter_account_id {
        fields.insert("reporter".into(), json!(id));
    }
    for (id, value) in &f.story_points {
        fields.insert(id.clone(), value.clone());
    }
    json!({ "key": key, "fields": fields })
}

/// The `work_items` row `tga jira sync` upserts for one ticket.
///
/// Keyed `(key, "jira")`, the same key `tga collect` writes for a
/// commit-referenced ticket, so the two paths refresh one row and never
/// duplicate it. `project` is the ticket's project key; `tags` and `url`
/// stay NULL as on the collect path.
/// Test: `work_item_row_uses_the_collect_path_key`.
#[must_use]
pub fn work_item_row(issue: &ChangelogIssue) -> WorkItemRow {
    let f = &issue.work_item;
    WorkItemRow {
        id: issue.key.clone(),
        source: WORK_ITEM_SOURCE.to_string(),
        title: f.summary.clone().unwrap_or_default(),
        status: f.status.clone().unwrap_or_default(),
        item_type: f.issue_type.clone().unwrap_or_default(),
        tags: None,
        project: Some(issue.project_key.clone()),
        url: None,
        raw_json: Some(raw_json(&issue.key, f).to_string()),
    }
}

/// Upsert the [`work_item_row`] for one synced ticket.
///
/// The one write `tga jira sync` makes to `work_items`; the scorer tests
/// store tickets through it too, so they exercise the sync's own write.
///
/// # Errors
///
/// Returns [`crate::core::TgaError::DbError`] if the upsert fails.
/// Test: `a_re_sync_after_scoring_adds_no_rows`,
/// `run_sync_upserts_one_work_item_per_synced_ticket`.
pub fn upsert_synced_work_item(
    conn: &rusqlite::Connection,
    issue: &ChangelogIssue,
) -> crate::core::Result<()> {
    upsert_work_item(conn, &work_item_row(issue))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::collect::jira::model::ChangelogApiIssue;
    use crate::core::{pm_effort, pm_work};

    /// Synthetic reporter account id carried by every fixture.
    pub(crate) const REPORTER_ID: &str = "000000:test-pm-1";

    /// One search result as JIRA returns it: a full reporter object, an
    /// assignee and a creator the sync must not store, and an ADF
    /// description with a mention node. Synthetic data only.
    pub(crate) fn api_issue(key: &str, parent: Option<&str>, points: Option<f64>) -> Value {
        let mut fields = json!({
            "project": {"key": "TST"},
            "updated": "2026-02-01T10:00:00.000+0000",
            "summary": "Build the importer for the staging tenant",
            "issuetype": {"name": "Story", "id": "10001"},
            "status": {"name": "In Progress", "id": "3"},
            "created": "2026-01-15T09:30:00.000+0000",
            "reporter": {"displayName": "Pat Example", "emailAddress": "pat@example.com",
                         "accountId": REPORTER_ID, "accountType": "atlassian"},
            "assignee": {"displayName": "Sam Example", "accountId": "000000:test-dev-2"},
            "creator": {"displayName": "Pat Example", "accountId": REPORTER_ID},
            "description": {"type": "doc", "version": 1, "content": [
                {"type": "paragraph", "content": [
                    {"type": "text", "text": "Import the staging tenant data nightly"},
                    {"type": "mention", "attrs": {"id": "000000:test-dev-2",
                                                  "text": "@Sam Example"}},
                    {"type": "text", "text": "and report failures",
                     "marks": [{"type": "link", "attrs": {"href": "mailto:ops@example.com"}}]}
                ]}
            ]},
            "customfield_99999": "unrelated"
        });
        if let Some(p) = parent {
            fields["parent"] = json!({"key": p, "id": "1", "fields": {
                "summary": "Parent", "assignee": {"displayName": "Sam Example"}}});
        }
        if let Some(sp) = points {
            fields["customfield_10016"] = json!(sp);
        }
        json!({"key": key, "fields": fields})
    }

    /// Parse [`api_issue`] the way the search walk does.
    pub(crate) fn changelog_issue(value: Value) -> ChangelogIssue {
        let api: ChangelogApiIssue = serde_json::from_value(value).expect("fixture parses");
        ChangelogIssue::from_api(api)
    }

    /// `issue` with a plain-text description.
    pub(crate) fn with_description(mut issue: Value, text: &str) -> Value {
        issue["fields"]["description"] = json!(text);
        issue
    }

    /// `issue` reported by account `id`.
    pub(crate) fn with_reporter(mut issue: Value, id: &str) -> Value {
        issue["fields"]["reporter"] = json!({"accountId": id});
        issue
    }

    /// [`api_issue`] with `title`, `issue_type`, `created`, `n` status
    /// transitions embedded as its changelog, and NO description (add one
    /// with [`with_description`]); the reporter is [`REPORTER_ID`].
    pub(crate) fn synced_issue(
        key: &str,
        title: &str,
        issue_type: &str,
        created: &str,
        parent: Option<&str>,
        points: Option<f64>,
        transitions: usize,
    ) -> Value {
        let mut v = api_issue(key, parent, points);
        v["fields"]["summary"] = json!(title);
        v["fields"]["issuetype"] = json!({"name": issue_type});
        v["fields"]["created"] = json!(created);
        if let Some(f) = v["fields"].as_object_mut() {
            f.remove("description");
        }
        let histories: Vec<Value> = (0..transitions)
            .map(|i| {
                json!({
                    "author": {"displayName": "Sam Example"},
                    "created": format!("2026-01-20T1{i}:00:00.000+0000"),
                    "items": [{"field": "status", "fromString": format!("S{i}"),
                               "toString": format!("S{}", i + 1)}]
                })
            })
            .collect();
        v["changelog"] = json!({"histories": histories, "total": transitions});
        v
    }

    /// A mock JIRA serving `issues` from `search/jql` and `comments[key]`
    /// comments per ticket (zero when absent).
    pub(crate) async fn mock_jira(
        issues: Vec<Value>,
        comments: &[(&str, usize)],
    ) -> wiremock::MockServer {
        use wiremock::matchers::{method, path, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "issues": issues })))
            .mount(&server)
            .await;
        for (key, n) in comments {
            let list: Vec<Value> = (0..*n)
                .map(|i| {
                    json!({"id": format!("{key}-c{i}"), "author": {"displayName": "Sam Example"},
                           "created": "2026-01-21T09:00:00.000+0000", "body": "ok"})
                })
                .collect();
            Mock::given(method("GET"))
                .and(path(format!("/rest/api/3/issue/{key}/comment")))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"maxResults": 100, "comments": list})),
                )
                .with_priority(1)
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path_regex(r"^/rest/api/3/issue/[^/]+/comment$"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"maxResults": 100, "comments": []})),
            )
            .with_priority(5)
            .mount(&server)
            .await;
        server
    }

    /// Store one search result the way `tga jira sync` does, without HTTP:
    /// its `work_items` row ([`upsert_synced_work_item`]), its embedded status
    /// transitions, and `comments` comment rows. Lets the scorer tests run
    /// on a host where no mock server can bind a port.
    pub(crate) fn store_synced(db: &crate::core::db::Database, issue: Value, comments: usize) {
        use crate::core::db::{
            upsert_comment_detail, upsert_ticket_transition, CommentDetailRow, TicketTransitionRow,
        };
        let issue = changelog_issue(issue);
        let conn = db.connection();
        upsert_synced_work_item(conn, &issue).expect("work item");
        for t in &issue.transitions {
            let row = TicketTransitionRow {
                ticket_key: issue.key.clone(),
                project_key: issue.project_key.clone(),
                from_status: t.from_status.clone(),
                to_status: t.to_status.clone(),
                transitioned_at: t.created.to_rfc3339(),
                author: t.author.clone(),
            };
            upsert_ticket_transition(conn, &row).expect("transition");
        }
        for i in 0..comments {
            let row = CommentDetailRow {
                ticket_key: issue.key.clone(),
                comment_id: format!("{}-c{i}", issue.key),
                project_key: issue.project_key.clone(),
                author: None,
                created_at: "2026-01-21T09:00:00+00:00".to_string(),
                body_len: 2,
            };
            upsert_comment_detail(conn, &row).expect("comment");
        }
    }

    /// A config pointing `tga jira sync` at `url` for project `TST`, with
    /// the account timezone pinned so no `/myself` route is needed.
    pub(crate) fn jira_config(url: &str) -> crate::core::config::Config {
        crate::core::config::Config {
            jira: Some(crate::core::config::JiraConfig {
                url: Some(url.to_string()),
                username: Some("sync@example.com".to_string()),
                token: Some("test-token".to_string()),
                project_key: Some("TST".to_string()),
                timezone: Some("UTC".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn search_fields_is_an_explicit_list_with_no_assignee_or_creator() {
        let fields = search_fields();
        for wanted in [
            "project",
            "updated",
            "summary",
            "issuetype",
            "status",
            "created",
            "parent",
            "description",
            "reporter",
        ] {
            assert!(fields.iter().any(|f| f == wanted), "missing {wanted}");
        }
        for id in STORY_POINT_FIELD_IDS {
            assert!(fields.iter().any(|f| f == id), "missing {id}");
        }
        for banned in ["*all", "*navigable", "assignee", "creator", "watches"] {
            assert!(!fields.iter().any(|f| f == banned), "requested {banned}");
        }
    }

    #[test]
    fn raw_json_round_trips_through_both_extractors() {
        let issue = changelog_issue(api_issue("TST-2", Some("TST-1"), Some(5.0)));
        let row = work_item_row(&issue);
        let raw = row.raw_json.as_deref();

        let effort = pm_effort::extract::extract_fields(raw);
        assert_eq!(effort.story_points, Some(5.0));
        assert_eq!(effort.parent_key.as_deref(), Some("TST-1"));

        let work = pm_work::extract::extract_fields(raw);
        assert_eq!(
            work.created.map(|c| c.to_rfc3339()).as_deref(),
            Some("2026-01-15T09:30:00+00:00")
        );
        assert_eq!(work.reporter.as_deref(), Some(REPORTER_ID));
        assert_eq!(
            work.description.as_deref(),
            Some("Import the staging tenant data nightly and report failures")
        );
        assert_eq!(row.item_type, "Story");
        assert_eq!(row.status, "In Progress");
        assert_eq!(row.title, "Build the importer for the staging tenant");
    }

    /// D3k: the reporter is stored as its bare account id, the description
    /// as plain text; no display name, email, assignee, creator, mention or
    /// link target reaches `raw_json`.
    #[test]
    fn raw_json_stores_only_the_reporter_account_id() {
        let issue = changelog_issue(api_issue("TST-2", Some("TST-1"), Some(5.0)));
        let raw = work_item_row(&issue).raw_json.expect("raw_json");
        let tree: Value = serde_json::from_str(&raw).expect("json");
        assert_eq!(tree["fields"]["reporter"], json!(REPORTER_ID));
        assert!(tree["fields"]["description"].is_string());

        let mut keys = Vec::new();
        collect_keys(&tree, &mut keys);
        for b in [
            "assignee",
            "creator",
            "displayName",
            "emailAddress",
            "accountId",
            "accountType",
            "summary",
            "attrs",
        ] {
            assert!(!keys.iter().any(|k| k == b), "{b} leaked into {raw}");
        }
        assert!(!raw.contains("example.com"), "an email leaked into {raw}");
        assert!(!raw.contains("Example"), "a name leaked into {raw}");
        assert!(
            !raw.contains("test-dev-2"),
            "the assignee leaked into {raw}"
        );
        assert!(!raw.contains("customfield_99999"), "unlisted field leaked");
    }

    #[test]
    fn work_item_row_uses_the_collect_path_key() {
        let row = work_item_row(&changelog_issue(api_issue("TST-7", None, None)));
        assert_eq!((row.id.as_str(), row.source.as_str()), ("TST-7", "jira"));
        assert_eq!(row.project.as_deref(), Some("TST"));
        assert_eq!(
            pm_effort::extract::extract_fields(row.raw_json.as_deref()),
            pm_effort::extract::EffortFields::default(),
            "no parent and no story points means neither is invented"
        );
    }

    fn collect_keys(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(m) => {
                for (k, child) in m {
                    out.push(k.clone());
                    collect_keys(child, out);
                }
            }
            Value::Array(a) => a.iter().for_each(|c| collect_keys(c, out)),
            _ => {}
        }
    }
}
