//! Migration v45 tests: `collect_run_reviewer_faults` (#314).
//!
//! Why: the table is new on every deployed database; the upgrade from v44
//! must create it with the column types the row writer and readers expect,
//! and be recorded once.
//! What: builds a v44 database, upgrades it to head, and checks the table's
//! columns, types, nullability and primary key, then re-runs the migrations.
//! Test: `migration_v45_creates_the_run_fault_table`.

use rusqlite::Connection;

/// Why: #314 AC3 — one row per `tga collect`, keyed by `run_id`, with
/// nullable counts (NULL = reviewer pass never ran).
/// What: migrates to v44, then to head; asserts the seven columns in order
/// with their declared types, `run_id` as the primary key, `started_at` NOT
/// NULL and the rest nullable; asserts v45 is recorded exactly once after a
/// second run.
/// Test: this test itself.
#[test]
fn migration_v45_creates_the_run_fault_table() {
    let mut conn = Connection::open_in_memory().expect("open");
    super::run_through(&mut conn, 44).expect("migrate to v44");
    let before: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'collect_run_reviewer_faults'",
            [],
            |r| r.get(0),
        )
        .expect("probe");
    assert_eq!(before, 0, "the table is new in v45");

    super::run(&mut conn).expect("migrate to head");

    // (name, type, notnull, pk)
    let cols: Vec<(String, String, i64, i64)> = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(collect_run_reviewer_faults)")
            .expect("prepare");
        stmt.query_map([], |r| Ok((r.get(1)?, r.get(2)?, r.get(3)?, r.get(5)?)))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    };
    let expected = [
        ("run_id", "INTEGER", 0, 1),
        ("started_at", "TEXT", 1, 0),
        ("finished_at", "TEXT", 0, 0),
        ("reviewer_pass_ran", "INTEGER", 1, 0),
        ("failed_403", "INTEGER", 0, 0),
        ("failed_404", "INTEGER", 0, 0),
        ("failed_other", "INTEGER", 0, 0),
    ];
    let got: Vec<(&str, &str, i64, i64)> = cols
        .iter()
        .map(|(n, t, nn, pk)| (n.as_str(), t.as_str(), *nn, *pk))
        .collect();
    assert_eq!(got, expected);

    super::run(&mut conn).expect("re-run is a no-op");
    let applied: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = 45",
            [],
            |r| r.get(0),
        )
        .expect("count v45 rows");
    assert_eq!(applied, 1, "v45 is recorded exactly once");
}
