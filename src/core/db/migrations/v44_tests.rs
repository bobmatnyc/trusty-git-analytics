//! Migration v44 tests: `fact_pm_effort.low_confidence` (#310).
//!
//! Why: v44 adds a column to a table that already holds scored rows on every
//! deployed database, and fills it from the rows' stored inputs. A fresh
//! database proves neither the fill nor that the existing rows survive.
//! What: builds a genuine v43 database with three `fact_pm_effort` rows,
//! upgrades it, and checks the derived flags, the unchanged scores, the
//! downgrade-safe column shape and idempotence.
//! Test: `migration_v44_flags_existing_rows_and_preserves_their_scores`.

use rusqlite::{params, Connection};

/// Insert one `work_items` row and a v43-era `fact_pm_effort` row for it.
fn seed(conn: &Connection, id: &str, score: Option<f64>, status: &str, inputs: &str) {
    conn.execute(
        "INSERT INTO work_items (id, source, title, status, item_type) \
         VALUES (?1, 'jira', 'Build the importer for the staging tenant', 'Done', 'Story')",
        [id],
    )
    .expect("insert work item");
    conn.execute(
        "INSERT INTO fact_pm_effort \
         (work_item_id, work_item_source, pm_name, week_key, effort_score, \
          effort_bucket, score_status, epic_children_count, description_word_count, \
          comment_count, transition_count, story_points, inputs_present, \
          age_days_at_score, formula_version, computed_at) \
         VALUES (?1, 'jira', NULL, '2026-W20', ?2, ?3, ?4, 0, 0, 0, 0, NULL, ?5, 90, \
                 'pm-effort-1', 1700000000)",
        params![id, score, score.map(|_| "LOW"), status, inputs],
    )
    .expect("insert v43-era effort row");
}

/// `(effort_score, low_confidence)` of one JIRA row.
fn read(conn: &Connection, id: &str) -> (Option<f64>, Option<i64>) {
    conn.query_row(
        "SELECT effort_score, low_confidence FROM fact_pm_effort \
         WHERE work_item_id = ?1 AND work_item_source = 'jira'",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .expect("read row")
}

/// Why: #310 — existing rows must be filterable right after the upgrade,
/// with their scores untouched, and an older binary must still be able to
/// write the table.
/// What: seeds a fully specified scored row, a scored row without story
/// points, and a deferred row at v43; upgrades to head; asserts the flags
/// are 0, 1 and 0 and the scores are byte-identical; asserts the column is
/// nullable with no default and an older binary's INSERT leaves it NULL;
/// re-runs the migrations and asserts v44 is recorded once.
/// Test: this test itself.
#[test]
fn migration_v44_flags_existing_rows_and_preserves_their_scores() {
    let mut conn = Connection::open_in_memory().expect("open");
    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .expect("enable foreign keys");
    super::run_through(&mut conn, 43).expect("migrate to v43");

    seed(
        &conn,
        "TST-1",
        Some(6.5),
        "SCORED",
        "DESCRIPTION,COMMENTS,TRANSITIONS,STORY_POINTS",
    );
    seed(&conn, "TST-2", Some(4.2), "SCORED", "COMMENTS,TRANSITIONS");
    seed(&conn, "TST-3", None, "DEFERRED_RECENT", "NONE");

    super::run(&mut conn).expect("migrate to head");

    assert_eq!(read(&conn, "TST-1"), (Some(6.5), Some(0)));
    assert_eq!(
        read(&conn, "TST-2"),
        (Some(4.2), Some(1)),
        "a score built without story points is flagged, and its value kept"
    );
    assert_eq!(
        read(&conn, "TST-3"),
        (None, Some(0)),
        "a deferred row has no score, so it is never low-confidence"
    );

    let (notnull, dflt): (i64, Option<String>) = conn
        .query_row(
            "SELECT \"notnull\", dflt_value FROM pragma_table_info('fact_pm_effort') \
             WHERE name = 'low_confidence'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("the column exists");
    assert_eq!(notnull, 0, "the column must be nullable");
    assert_eq!(dflt, None, "and carry no default");

    // An older binary's INSERT OR REPLACE never names the new column.
    conn.execute(
        "INSERT OR REPLACE INTO fact_pm_effort \
         (work_item_id, work_item_source, pm_name, week_key, effort_score, \
          effort_bucket, score_status, epic_children_count, description_word_count, \
          comment_count, transition_count, story_points, inputs_present, \
          age_days_at_score, formula_version, computed_at) \
         VALUES ('TST-2', 'jira', NULL, '2026-W20', 4.2, 'LOW', 'SCORED', 0, 0, 0, 0, \
                 NULL, 'COMMENTS,TRANSITIONS', 91, 'pm-effort-1', 1700000001)",
        [],
    )
    .expect("an older binary's write must still succeed");
    assert_eq!(read(&conn, "TST-2"), (Some(4.2), None));

    super::run(&mut conn).expect("re-run is idempotent");
    let applied: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = 44",
            [],
            |r| r.get(0),
        )
        .expect("count v44 rows");
    assert_eq!(applied, 1, "v44 is recorded exactly once");
}
