//! Migration v47 tests: `pull_requests` commit-list columns (#329).
//!
//! Why: every deployed database already holds `pull_requests` rows; the
//! upgrade must add three nullable columns and leave `commit_shas` unchanged.
//! What: builds a v46 database with one row, upgrades to head, checks the new
//! columns and the untouched row, then re-runs the migrations.
//! Test: `migration_v47_adds_the_commit_list_columns_to_a_v46_database`.

use rusqlite::Connection;

/// Why: #329 criterion 1 — additive only, registered like v46.
/// What: seeds a merged PR at v46, migrates to head, asserts the three new
/// columns (types, nullable), NULL values on the old row, `commit_shas`
/// unchanged, and v47 recorded once after a second run.
/// Test: this test itself.
#[test]
fn migration_v47_adds_the_commit_list_columns_to_a_v46_database() {
    let mut conn = Connection::open_in_memory().expect("open");
    super::run_through(&mut conn, 46).expect("migrate to v46");
    conn.execute_batch(
        "INSERT INTO pull_requests \
         (provider, repository, pr_number, title, author, state, created_at, merged_at, \
          commit_shas) \
         VALUES ('github', 'acme/widgets', 7, 'T', 'u', 'merged', '2024-01-01T00:00:00Z', \
                 '2024-01-02T00:00:00Z', '[\"abc\"]');",
    )
    .expect("seed v46 row");

    super::run(&mut conn).expect("migrate to head");

    let cols: Vec<(String, String, i64)> = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(pull_requests)")
            .expect("prepare");
        stmt.query_map([], |r| Ok((r.get(1)?, r.get(2)?, r.get(3)?)))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    };
    for (name, ty) in [
        ("pr_commit_shas", "TEXT"),
        ("pr_commit_list_status", "TEXT"),
        ("pr_commit_list_total", "INTEGER"),
    ] {
        let col = cols.iter().find(|c| c.0 == name).expect(name);
        assert_eq!(
            (col.1.as_str(), col.2),
            (ty, 0),
            "{name} type and nullability"
        );
    }

    let row: (String, Option<String>, Option<String>, Option<i64>) = conn
        .query_row(
            "SELECT commit_shas, pr_commit_shas, pr_commit_list_status, pr_commit_list_total \
             FROM pull_requests WHERE pr_number = 7",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .expect("read row");
    assert_eq!(row, ("[\"abc\"]".to_string(), None, None, None));

    super::run(&mut conn).expect("re-run is a no-op");
    let applied: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = 47",
            [],
            |r| r.get(0),
        )
        .expect("count v47 rows");
    assert_eq!(applied, 1, "v47 is recorded exactly once");
}
