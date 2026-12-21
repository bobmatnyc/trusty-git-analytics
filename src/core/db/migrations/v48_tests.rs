//! Migration v48 tests: `pr_list_watermarks` (#337).
//!
//! Why: every deployed database is at v47; the upgrade must add the watermark
//! table and leave `pull_requests` untouched.
//! What: builds a v47 database with one PR row, upgrades to head, checks the
//! table's key and the untouched row, then re-runs the migrations.
//! Test: `migration_v48_adds_the_pr_list_watermarks_table_to_a_v47_database`.

use rusqlite::Connection;

/// Why: #337 criterion 2 — the watermark needs a numbered, additive
/// migration registered like v47.
/// What: seeds a PR at v47, migrates to head, asserts the table exists with a
/// `(provider, repository)` key that rejects a duplicate, the PR row survives,
/// and v48 is recorded once after a second run.
/// Test: this test itself.
#[test]
fn migration_v48_adds_the_pr_list_watermarks_table_to_a_v47_database() {
    let mut conn = Connection::open_in_memory().expect("open");
    super::run_through(&mut conn, 47).expect("migrate to v47");
    conn.execute_batch(
        "INSERT INTO pull_requests \
         (provider, repository, pr_number, title, author, state, created_at, commit_shas) \
         VALUES ('github', 'acme/widgets', 7, 'T', 'u', 'open', '2024-01-01T00:00:00Z', '[]');",
    )
    .expect("seed v47 row");

    super::run(&mut conn).expect("migrate to head");

    conn.execute(
        "INSERT INTO pr_list_watermarks (provider, repository, listed_through, listed_at) \
         VALUES ('github', 'acme/widgets', '2024-01-01T00:00:00Z', '2024-01-02T00:00:00Z')",
        [],
    )
    .expect("insert watermark");
    let dup = conn.execute(
        "INSERT INTO pr_list_watermarks (provider, repository, listed_through, listed_at) \
         VALUES ('github', 'acme/widgets', '2024-02-01T00:00:00Z', '2024-02-02T00:00:00Z')",
        [],
    );
    assert!(dup.is_err(), "(provider, repository) is the primary key");

    let prs: i64 = conn
        .query_row("SELECT COUNT(*) FROM pull_requests", [], |r| r.get(0))
        .expect("count PRs");
    assert_eq!(prs, 1, "the v47 PR row survives the upgrade");

    super::run(&mut conn).expect("re-run is a no-op");
    let applied: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = 48",
            [],
            |r| r.get(0),
        )
        .expect("count v48 rows");
    assert_eq!(applied, 1, "v48 is recorded exactly once");
}
