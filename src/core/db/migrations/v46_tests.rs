//! Migration v46 tests: `pr_reviewer_fetch_failures` (#320).
//!
//! Why: the table is new on every deployed database, which already holds
//! `pull_requests` and `collect_run_reviewer_faults` rows; the upgrade must
//! leave those rows and `reviews_checked_at` unchanged and be recorded once.
//! What: builds a v45 database with rows, upgrades it to head, checks the new
//! table's shape and its cascade from `pull_requests`, then re-runs the
//! migrations.
//! Test: `migration_v46_adds_the_failure_table_to_a_v45_database`.

use rusqlite::Connection;

/// Why: #320 acceptance criterion 4 — a new versioned migration, additive,
/// idempotent under the runner, with no existing column changing meaning.
/// What: migrates to v45 and seeds one GitHub PR with a reviews-checked marker
/// and one run-fault row; upgrades to head; asserts the three columns with
/// their types, nullability and primary key, the seeded rows unchanged, a
/// failure row deleted with its PR, and v46 recorded once after a second run.
/// Test: this test itself.
#[test]
fn migration_v46_adds_the_failure_table_to_a_v45_database() {
    let mut conn = Connection::open_in_memory().expect("open");
    super::run_through(&mut conn, 45).expect("migrate to v45");
    conn.execute_batch(
        "INSERT INTO pull_requests \
         (provider, repository, pr_number, title, author, state, created_at, commit_shas, \
          updated_at, reviews_checked_at) \
         VALUES ('github', 'acme/widgets', 7, 'T', 'u', 'open', '2024-01-01T00:00:00Z', \
                 '[]', '2024-02-01T00:00:00Z', '2024-02-01T00:00:00Z'); \
         INSERT INTO collect_run_reviewer_faults \
         (run_id, started_at, reviewer_pass_ran, failed_403, failed_404, failed_other) \
         VALUES (1, '2024-02-02T00:00:00.000Z', 1, 3, 0, 0);",
    )
    .expect("seed v45 rows");
    let table_count = |conn: &Connection| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'pr_reviewer_fetch_failures'",
            [],
            |r| r.get(0),
        )
        .expect("probe")
    };
    assert_eq!(table_count(&conn), 0, "the table is new in v46");

    super::run(&mut conn).expect("migrate to head");

    // (name, type, notnull, pk)
    let cols: Vec<(String, String, i64, i64)> = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(pr_reviewer_fetch_failures)")
            .expect("prepare");
        stmt.query_map([], |r| Ok((r.get(1)?, r.get(2)?, r.get(3)?, r.get(5)?)))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    };
    let got: Vec<(&str, &str, i64, i64)> = cols
        .iter()
        .map(|(n, t, nn, pk)| (n.as_str(), t.as_str(), *nn, *pk))
        .collect();
    assert_eq!(
        got,
        [
            ("pr_id", "INTEGER", 0, 1),
            ("http_status", "INTEGER", 1, 0),
            ("failed_at", "TEXT", 1, 0),
        ]
    );

    let (pr_id, marker): (i64, String) = conn
        .query_row(
            "SELECT id, reviews_checked_at FROM pull_requests WHERE pr_number = 7",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("read pr");
    assert_eq!(
        marker, "2024-02-01T00:00:00Z",
        "the v39 marker is untouched"
    );
    let failed_403: i64 = conn
        .query_row(
            "SELECT failed_403 FROM collect_run_reviewer_faults WHERE run_id = 1",
            [],
            |r| r.get(0),
        )
        .expect("read run row");
    assert_eq!(failed_403, 3, "the v45 run row is untouched");

    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .expect("enable fks");
    conn.execute(
        "INSERT INTO pr_reviewer_fetch_failures (pr_id, http_status, failed_at) \
         VALUES (?1, 403, '2024-02-03T00:00:00.000Z')",
        [pr_id],
    )
    .expect("insert failure row");
    conn.execute("DELETE FROM pull_requests WHERE id = ?1", [pr_id])
        .expect("delete pr");
    let left: i64 = conn
        .query_row("SELECT COUNT(*) FROM pr_reviewer_fetch_failures", [], |r| {
            r.get(0)
        })
        .expect("count failure rows");
    assert_eq!(left, 0, "deleting the PR deletes its failure row");

    super::run(&mut conn).expect("re-run is a no-op");
    assert_eq!(table_count(&conn), 1);
    let applied: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = 46",
            [],
            |r| r.get(0),
        )
        .expect("count v46 rows");
    assert_eq!(applied, 1, "v46 is recorded exactly once");
}
