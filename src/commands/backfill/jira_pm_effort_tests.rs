//! JIRA tickets stored by `tga jira sync` reach `fact_pm_effort` through
//! `tga backfill pm-work` then `tga backfill pm-effort`.
//!
//! Most tests store each ticket with `store_synced`, which writes exactly
//! what the sync writes (the `work_items` projection, embedded transitions
//! and comment rows) without HTTP. `jira_sync_then_backfills_score_synced_tickets`
//! drives the real `run_sync` against a mock JIRA. Synthetic data only.

use chrono::{DateTime, TimeZone, Utc};
use serde_json::Value;
use tga::collect::jira::work_item::tests::{jira_config, mock_jira, store_synced, synced_issue};
use tga::core::db::Database;

use super::pm_effort::backfill_pm_effort_at;
use super::pm_work::backfill_pm_work;

/// Created well outside the recency floor relative to [`scored_at`].
const OLD: &str = "2026-01-02T09:00:00.000+0000";

/// The scoring instant every test uses.
fn scored_at() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0)
        .single()
        .expect("instant")
}

/// An epic and two children; `TST-2` carries 5 story points, 2 status
/// transitions and (when stored with comments) its comment rows.
fn corpus() -> Vec<(Value, usize)> {
    vec![
        (
            synced_issue(
                "TST-1",
                "Plan the importer rollout across tenants",
                "Epic",
                OLD,
                None,
                None,
                1,
            ),
            0,
        ),
        (
            synced_issue(
                "TST-2",
                "Build the importer for the staging tenant",
                "Story",
                OLD,
                Some("TST-1"),
                Some(5.0),
                2,
            ),
            3,
        ),
        (
            synced_issue(
                "TST-3",
                "Backfill the importer for older tenant data",
                "Task",
                OLD,
                Some("TST-1"),
                None,
                0,
            ),
            0,
        ),
    ]
}

fn store(db: &Database, tickets: Vec<(Value, usize)>) {
    for (issue, comments) in tickets {
        store_synced(db, issue, comments);
    }
}

fn backfill(db: &mut Database, at: DateTime<Utc>) {
    backfill_pm_work(db, false).expect("pm-work");
    backfill_pm_effort_at(db, false, at).expect("pm-effort");
}

/// One `fact_pm_effort` row for a JIRA ticket.
#[derive(Debug, PartialEq)]
struct Effort {
    status: String,
    score: Option<f64>,
    story_points: Option<f64>,
    children: i64,
    comments: i64,
    transitions: i64,
}

fn effort(db: &Database, id: &str) -> Option<Effort> {
    db.connection()
        .query_row(
            "SELECT score_status, effort_score, story_points, epic_children_count, \
                    comment_count, transition_count \
             FROM fact_pm_effort WHERE work_item_id = ?1 AND work_item_source = 'jira'",
            [id],
            |r| {
                Ok(Effort {
                    status: r.get(0)?,
                    score: r.get(1)?,
                    story_points: r.get(2)?,
                    children: r.get(3)?,
                    comments: r.get(4)?,
                    transitions: r.get(5)?,
                })
            },
        )
        .ok()
}

fn count(db: &Database, sql: &str) -> i64 {
    db.connection()
        .query_row(sql, [], |r| r.get(0))
        .expect("count")
}

#[test]
fn a_synced_story_pointed_child_is_scored_with_its_story_points() {
    let mut db = Database::open_in_memory().expect("db");
    store(&db, corpus());
    backfill(&mut db, scored_at());

    let child = effort(&db, "TST-2").expect("the child is scored");
    assert_eq!(child.status, "SCORED");
    assert_eq!(child.story_points, Some(5.0));
}

#[test]
fn a_synced_epic_counts_its_synced_children() {
    let mut db = Database::open_in_memory().expect("db");
    store(&db, corpus());
    backfill(&mut db, scored_at());

    let epic = effort(&db, "TST-1").expect("the epic is scored");
    assert_eq!(epic.status, "SCORED");
    assert_eq!(epic.children, 2);
}

#[test]
fn synced_comment_and_transition_counts_reach_the_score() {
    let mut db = Database::open_in_memory().expect("db");
    store(&db, corpus());
    backfill(&mut db, scored_at());

    let child = effort(&db, "TST-2").expect("scored");
    assert_eq!((child.comments, child.transitions), (3, 2));
    let quiet = effort(&db, "TST-3").expect("scored");
    assert_eq!((quiet.comments, quiet.transitions), (0, 0));
    assert!(
        child.score > quiet.score,
        "comments, transitions and story points raise the score: {child:?} vs {quiet:?}"
    );
}

/// Re-storing the same tickets after scoring (the next sync run) adds no
/// row to any table and leaves the scores as they were.
#[test]
fn a_re_sync_after_scoring_adds_no_rows() {
    let mut db = Database::open_in_memory().expect("db");
    store(&db, corpus());
    backfill(&mut db, scored_at());
    let before = effort(&db, "TST-2");

    store(&db, corpus());
    backfill(&mut db, scored_at());

    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM work_items WHERE source = 'jira'"),
        3
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM fact_pm_effort"), 3);
    assert_eq!(effort(&db, "TST-2"), before);
}

/// The real `tga jira sync` path: mock JIRA, then both backfills.
#[tokio::test]
async fn jira_sync_then_backfills_score_synced_tickets() {
    let (issues, comments): (Vec<Value>, Vec<usize>) = corpus().into_iter().unzip();
    let keys = ["TST-1", "TST-2", "TST-3"];
    let per_key: Vec<(&str, usize)> = keys.into_iter().zip(comments).collect();
    let server = mock_jira(issues, &per_key).await;

    let mut db = Database::open_in_memory().expect("db");
    crate::commands::jira::run_sync(
        jira_config(&server.uri()),
        &mut db,
        crate::commands::jira::JiraSyncArgs::default(),
    )
    .await
    .expect("sync");
    backfill(&mut db, scored_at());

    let child = effort(&db, "TST-2").expect("scored");
    assert_eq!(
        (child.story_points, child.comments, child.transitions),
        (Some(5.0), 3, 2)
    );
    assert_eq!(effort(&db, "TST-1").expect("scored").children, 2);
}

/// Behaviour the requesting issue asks of JIRA tickets beyond plain
/// scoring: how freshly filed epics are treated, and that the work tier
/// gates what is scored.
mod deferred_epics_and_work_gate {
    use super::*;

    /// Several epics filed on the same day, scored two days later, get no
    /// score (NULL, status DEFERRED_RECENT) rather than a low one; the same
    /// epics scored after the recency floor are scored.
    #[test]
    fn same_day_epics_are_deferred_not_scored_low() {
        let filed = "2026-05-30T09:00:00.000+0000";
        let titles = [
            "Plan the importer rollout across tenants",
            "Plan the exporter rollout across tenants",
            "Plan the archive rollout across tenants",
        ];
        let epics: Vec<(Value, usize)> = titles
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let key = format!("TST-{}", 10 + i);
                (synced_issue(&key, t, "Epic", filed, None, None, 0), 0)
            })
            .collect();
        let mut db = Database::open_in_memory().expect("db");
        store(&db, epics);

        backfill(&mut db, scored_at());
        for i in 0..titles.len() {
            let row = effort(&db, &format!("TST-{}", 10 + i)).expect("a row is written");
            assert_eq!(row.status, "DEFERRED_RECENT");
            assert_eq!(row.score, None, "a deferred epic carries no score");
        }

        let later = Utc
            .with_ymd_and_hms(2026, 7, 1, 0, 0, 0)
            .single()
            .expect("instant");
        backfill(&mut db, later);
        for i in 0..titles.len() {
            let row = effort(&db, &format!("TST-{}", 10 + i)).expect("row");
            assert_eq!(row.status, "SCORED");
            assert!(row.score.is_some());
        }
    }

    /// A terse ticket is excluded by `fact_pm_work` and never reaches
    /// `fact_pm_effort`; its substantive sibling does.
    #[test]
    fn terse_tickets_are_excluded_before_scoring() {
        let mut db = Database::open_in_memory().expect("db");
        store(
            &db,
            vec![
                (
                    synced_issue("TST-20", "Phase 3", "Task", OLD, None, None, 0),
                    0,
                ),
                (
                    synced_issue(
                        "TST-21",
                        "Build the importer for the staging tenant",
                        "Task",
                        OLD,
                        None,
                        None,
                        0,
                    ),
                    0,
                ),
            ],
        );
        backfill(&mut db, scored_at());

        let reason: String = db
            .connection()
            .query_row(
                "SELECT exclusion_reason FROM fact_pm_work \
                 WHERE work_item_id = 'TST-20' AND work_item_source = 'jira'",
                [],
                |r| r.get(0),
            )
            .expect("the terse ticket is classified");
        assert_eq!(reason, "TERSE_TITLE");
        assert_eq!(effort(&db, "TST-20"), None, "excluded before scoring");
        assert!(effort(&db, "TST-21").is_some(), "its sibling is scored");
    }
}

/// D3k: the sync stores the description and the reporter account id, so
/// the work tier reads both for JIRA tickets.
mod description_and_reporter {
    use super::*;
    use tga::collect::jira::work_item::tests::{with_description, with_reporter, REPORTER_ID};

    const FIVE_WORDS: &str = "Build the importer for staging";

    /// `(exclusion_reason, pm_name)` of one JIRA `fact_pm_work` row.
    fn verdict(db: &Database, id: &str) -> (String, Option<String>) {
        db.connection()
            .query_row(
                "SELECT exclusion_reason, pm_name FROM fact_pm_work \
                 WHERE work_item_id = ?1 AND work_item_source = 'jira'",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("classified")
    }

    fn five_word_ticket(key: &str) -> Value {
        synced_issue(key, FIVE_WORDS, "Story", OLD, None, Some(3.0), 2)
    }

    #[test]
    fn a_five_word_jira_title_with_a_description_is_meaningful() {
        let mut db = Database::open_in_memory().expect("db");
        let issue = with_description(five_word_ticket("TST-30"), "Load each tenant nightly.");
        store(&db, vec![(issue, 1)]);
        backfill(&mut db, scored_at());

        assert_eq!(verdict(&db, "TST-30").0, "NONE");
        assert_eq!(
            effort(&db, "TST-30").expect("scored").status,
            "SCORED",
            "a meaningful ticket reaches the effort tier"
        );
    }

    #[test]
    fn a_five_word_jira_title_without_a_description_is_still_terse() {
        let mut db = Database::open_in_memory().expect("db");
        store(&db, vec![(five_word_ticket("TST-31"), 1)]);
        backfill(&mut db, scored_at());

        assert_eq!(verdict(&db, "TST-31").0, "TERSE_TITLE");
        assert_eq!(effort(&db, "TST-31"), None);
    }

    /// Covers the name-marker rule only: bot detection matches markers such
    /// as `automation` in the stored reporter, which for JIRA is the account
    /// id. The synthetic id here carries a marker; production JIRA account
    /// ids are opaque and will not, so this does not show that real
    /// automation accounts are excluded (that needs `accountType`, pending a
    /// ruling).
    #[test]
    fn a_reporter_id_carrying_a_bot_marker_is_excluded() {
        let mut db = Database::open_in_memory().expect("db");
        let issue = with_reporter(
            synced_issue(
                "TST-32",
                "Rotate the staging tenant credentials on schedule",
                "Task",
                OLD,
                None,
                None,
                0,
            ),
            "000000:automation-bot",
        );
        store(&db, vec![(issue, 0)]);
        backfill(&mut db, scored_at());

        assert_eq!(verdict(&db, "TST-32").0, "AUTO_GENERATED");
        assert_eq!(effort(&db, "TST-32"), None);
    }

    #[test]
    fn pm_name_is_the_reporter_account_id() {
        let mut db = Database::open_in_memory().expect("db");
        let issue = with_description(five_word_ticket("TST-33"), "Load each tenant nightly.");
        store(&db, vec![(issue, 0)]);
        backfill(&mut db, scored_at());

        assert_eq!(verdict(&db, "TST-33").1.as_deref(), Some(REPORTER_ID));
        let effort_pm: Option<String> = db
            .connection()
            .query_row(
                "SELECT pm_name FROM fact_pm_effort \
                 WHERE work_item_id = 'TST-33' AND work_item_source = 'jira'",
                [],
                |r| r.get(0),
            )
            .expect("effort row");
        assert_eq!(effort_pm.as_deref(), Some(REPORTER_ID));
    }
}

/// #310 (cto-reports #408 Q6, option A): a ticket without story points is
/// scored from the signals it has and flagged low-confidence; a ticket with
/// story points and a description keeps its score and is not flagged.
mod low_confidence {
    use super::*;
    use tga::collect::jira::work_item::tests::with_description;
    use tga::core::db::count_low_confidence;

    const DESCRIPTION: &str = "Load each tenant nightly.";

    /// `(score_status, effort_score, low_confidence)` of one JIRA row.
    fn flagged(db: &Database, id: &str) -> (String, Option<f64>, Option<i64>) {
        db.connection()
            .query_row(
                "SELECT score_status, effort_score, low_confidence FROM fact_pm_effort \
                 WHERE work_item_id = ?1 AND work_item_source = 'jira'",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .expect("effort row")
    }

    /// No story points: 3 transitions and 2 comments carry the score.
    fn unpointed() -> (Value, usize) {
        let issue = synced_issue(
            "TST-40",
            "Backfill the importer for older tenant data",
            "Task",
            OLD,
            None,
            None,
            3,
        );
        (with_description(issue, DESCRIPTION), 2)
    }

    /// 5 story points, a description, 2 transitions and 3 comments.
    fn pointed() -> (Value, usize) {
        let issue = synced_issue(
            "TST-41",
            "Build the importer for the staging tenant",
            "Story",
            OLD,
            None,
            Some(5.0),
            2,
        );
        (with_description(issue, DESCRIPTION), 3)
    }

    #[test]
    fn a_synced_ticket_without_story_points_is_scored_and_flagged_low_confidence() {
        let mut db = Database::open_in_memory().expect("db");
        store(&db, vec![unpointed(), pointed()]);
        backfill(&mut db, scored_at());

        // 1.0 + 0.1 description (4 words) + 1.6 comments + 1.5 transitions.
        assert_eq!(
            flagged(&db, "TST-40"),
            ("SCORED".to_string(), Some(4.2), Some(1)),
            "scored, not deferred, and flagged"
        );
        assert_eq!(
            count_low_confidence(db.connection()).expect("count"),
            1,
            "reports can count the flagged rows"
        );
    }

    #[test]
    fn a_synced_ticket_with_story_points_keeps_its_score_and_is_not_flagged() {
        let mut db = Database::open_in_memory().expect("db");
        store(&db, vec![pointed()]);
        backfill(&mut db, scored_at());

        // 1.0 + 0.1 description + 2.4 comments + 1.0 transitions + 2.0
        // story points: the pre-#310 score, unchanged.
        assert_eq!(
            flagged(&db, "TST-41"),
            ("SCORED".to_string(), Some(6.5), Some(0))
        );
    }
}
