//! `tga correlate` (#272): the correlation pass, headless.
//!
//! Why: the pass that writes `commit_work_items` and rebuilds `pr_work_items`
//! ran only from `tga tui` (interactive) and `tga audit` (which also collects
//! over the network), so a scheduled job could not build the link tables and
//! `tga linear match-report` read an empty `pr_work_items`.
//! What: [`run`] opens the database and calls
//! [`tga::collect::correlate_commits`] unchanged, with the disabled progress
//! bus. No TTY, no network, no credentials.
//! Test: `tests` below.

use std::path::Path;

use clap::Args;

use tga::collect::{correlate_commits, CorrelationOutcome};
use tga::core::config::expand_path;
use tga::core::db::Database;
use tga::core::progress::ProgressBus;

/// Arguments for `tga correlate`. The verb takes no flags of its own; the
/// database comes from the global `--config` / `--database` flags.
#[derive(Args, Debug, Default, Clone, PartialEq, Eq)]
#[command(
    about = "Link commits and pull requests to board items already in the database \
             (no network, no credentials).",
    long_about = "Run the deterministic correlation pass that `tga tui` runs on `c` and \
`tga audit` runs after collection:\n\
- adds commit_work_items rows for commits whose ticket key matches a stored\n\
  work item (existing rows are kept);\n\
- rebuilds pr_work_items from Linear attachments and the PR branch, title,\n\
  body and commit keys.\n\n\
Reads and writes only the local database; no network call, no credentials, no\n\
TTY. The database must already exist. Exit 0 on success; non-zero when the\n\
database cannot be opened or the pass fails. Applies pending schema migrations.",
    after_help = "EXAMPLES:\n\
  tga correlate\n\
  tga --database ~/data/tga.db correlate"
)]
pub struct CorrelateArgs {}

/// Run `tga correlate` against `db_path` and print the outcome.
///
/// Why: dispatched from `main` before the shared `Database::open`, which
/// creates a missing file; a scheduled job pointed at a wrong path would then
/// print a zero summary and exit 0 (#272).
/// What: refuses a path that is not an existing, non-empty file; opens it
/// with the migrating, WAL [`Database::open`] (this verb writes); runs
/// [`correlate_commits`]; prints `correlated N commit(s): <summary>` to
/// stdout only after the pass returns `Ok`.
/// Test: `tests::correlate_links_prs_and_is_idempotent`,
/// `tests::correlate_refuses_a_missing_database`,
/// `tests::correlate_errors_on_a_non_sqlite_file`,
/// `tests::correlate_refuses_a_zero_byte_database`,
/// `tests::correlate_errors_when_the_pass_fails`.
///
/// # Errors
///
/// A missing, empty or non-file path; a database open or migration failure;
/// any error of [`correlate_commits`].
pub fn run(db_path: &Path, _args: &CorrelateArgs) -> anyhow::Result<CorrelationOutcome> {
    let resolved = expand_path(db_path);
    // #272: never mint an empty database and report zero links for it.
    let meta = std::fs::metadata(&resolved).map_err(|e| {
        anyhow::anyhow!(
            "database {} cannot be read ({e}); tga correlate needs an existing database \
             — run `tga collect` first or pass --database",
            resolved.display()
        )
    })?;
    anyhow::ensure!(
        meta.is_file() && meta.len() > 0,
        "database {} is not a non-empty file; tga correlate needs an existing database",
        resolved.display()
    );
    tracing::info!(path = %resolved.display(), "opening database for correlation");
    let mut db = Database::open(&resolved)?;
    let outcome = correlate_commits(db.connection_mut(), &ProgressBus::disabled())?;
    println!(
        "correlated {} commit(s): {}",
        outcome.scanned,
        outcome.summary()
    );
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use rusqlite::{params, Connection};

    use super::*;
    use crate::commands::linear::{render_match_report, MatchReportArgs};
    use tga::core::config::Config;
    use tga::core::db::work_items::{upsert_work_item, WorkItemRow};

    fn work_item(id: &str) -> WorkItemRow {
        WorkItemRow {
            id: id.into(),
            source: "linear".into(),
            title: format!("Item {id}"),
            status: "Done".into(),
            item_type: "Issue".into(),
            tags: None,
            project: None,
            url: None,
            raw_json: None,
        }
    }

    fn insert_pr(conn: &Connection, n: i64, title: &str, head_ref: &str) {
        conn.execute(
            "INSERT INTO pull_requests \
             (provider, repository, pr_number, title, author, state, created_at, \
              commit_shas, head_ref) \
             VALUES ('github', 'pacerevenue/rates', ?1, ?2, 'ada', 'merged', \
                     '2026-03-02T00:00:00Z', '[]', ?3)",
            params![n, title, head_ref],
        )
        .expect("insert pr");
    }

    fn insert_attachment(conn: &Connection, identifier: &str, url: &str) {
        let linear_id = format!("uuid-{identifier}");
        conn.execute(
            "INSERT INTO linear_issues (identifier, title, state, team, team_key, fetched_at, \
                                        linear_id) \
             VALUES (?1, 't', 'Done', 'Pace', 'PLA', '2026-01-01T00:00:00Z', ?2)",
            params![identifier, linear_id],
        )
        .expect("insert issue");
        conn.execute(
            "INSERT INTO linear_issue_attachments (issue_id, url, source_type, title) \
             VALUES (?1, ?2, 'github', 'PR')",
            params![linear_id, url],
        )
        .expect("insert attachment");
    }

    /// A file database with Linear work items, one commit carrying a key,
    /// and five PRs: title key, branch key, attachment only, no key, and a
    /// key with no work item.
    fn seeded_file(dir: &tempfile::TempDir) -> PathBuf {
        let path = dir.path().join("tga.db");
        let db = Database::open(&path).expect("create db");
        let c = db.connection();
        for id in ["PLA-1", "PLA-2", "PLA-3"] {
            upsert_work_item(c, &work_item(id)).expect("work item");
        }
        c.execute(
            "INSERT INTO commits (sha, author_name, author_email, timestamp, message, \
                                  repository) \
             VALUES ('c1', 'A', 'a@x', '2026-03-01T00:00:00Z', 'PLA-1: fix rounding', 'rates')",
            [],
        )
        .expect("insert commit");
        insert_pr(c, 1, "PLA-1: fix rounding", "fix-rounding");
        insert_pr(c, 2, "tidy rates", "feature/PLA-2-tidy");
        insert_pr(c, 3, "misc", "misc");
        insert_attachment(c, "PLA-3", "https://github.com/pacerevenue/rates/pull/3");
        insert_pr(c, 4, "chore: bump deps", "deps");
        insert_pr(c, 5, "PLA-99: unknown ticket", "x");
        drop(db);
        path
    }

    fn pr_links(path: &Path) -> Vec<(i64, String, String)> {
        let conn = Connection::open(path).expect("reopen");
        let mut stmt = conn
            .prepare(
                "SELECT pr_number, work_item_id, source FROM pr_work_items \
                 ORDER BY pr_number, work_item_id, source",
            )
            .expect("prepare");
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .expect("query")
            .collect::<std::result::Result<_, _>>()
            .expect("rows")
    }

    fn commit_links(path: &Path) -> i64 {
        Connection::open(path)
            .expect("reopen")
            .query_row("SELECT COUNT(*) FROM commit_work_items", [], |r| r.get(0))
            .expect("count")
    }

    /// #272: the verb links exactly the PRs with evidence, in the database
    /// it was given, and a second run leaves the same rows.
    #[test]
    fn correlate_links_prs_and_is_idempotent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = seeded_file(&dir);
        let expected: Vec<(i64, String, String)> = vec![
            (1, "PLA-1".into(), "title".into()),
            (2, "PLA-2".into(), "branch".into()),
            (3, "PLA-3".into(), "attachment".into()),
        ];

        let first = run(&path, &CorrelateArgs::default()).expect("first run");
        assert_eq!(pr_links(&path), expected);
        assert_eq!(first.pr_links, 3);
        assert_eq!((first.scanned, first.linked), (1, 1));
        assert_eq!(commit_links(&path), 1);

        let second = run(&path, &CorrelateArgs::default()).expect("second run");
        assert_eq!(pr_links(&path), expected);
        assert_eq!(second.pr_links, 3);
        assert_eq!((second.linked, second.already_linked), (0, 1));
        assert_eq!(commit_links(&path), 1);
    }

    /// #272: after the verb runs, the match report counts the linked PRs.
    #[test]
    fn match_report_counts_prs_with_a_ticket_after_correlate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = seeded_file(&dir);
        let config: Config = serde_yaml::from_str(
            "repositories:\n  - path: /src/rates\n    github_repo: pacerevenue/rates\n\
             linear:\n  repos: [pacerevenue]\n",
        )
        .expect("yaml");
        let report = |p: &Path| {
            let db = Database::open(p).expect("open");
            render_match_report(&config, &db, &MatchReportArgs::default()).expect("report")
        };
        assert!(report(&path).contains("5 total, 0 with a ticket"));

        run(&path, &CorrelateArgs::default()).expect("correlate");
        let out = report(&path);
        assert!(out.contains("5 total, 3 with a ticket, 2 without"), "{out}");
    }

    /// #272 fail-open check: a missing path is an error, and no file is
    /// created in its place.
    #[test]
    fn correlate_refuses_a_missing_database() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("absent.db");
        let err = run(&path, &CorrelateArgs::default()).expect_err("missing db must fail");
        assert!(err.to_string().contains("cannot be read"), "{err}");
        assert!(!path.exists(), "a missing database was created");
    }

    /// #272 fail-open check: a file that is not SQLite fails the open.
    #[test]
    fn correlate_errors_on_a_non_sqlite_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("garbage.db");
        std::fs::write(&path, vec![0x5a_u8; 8192]).expect("write garbage");
        assert!(run(&path, &CorrelateArgs::default()).is_err());
    }

    /// #272 fail-open check: a zero-byte file is refused and left untouched,
    /// never migrated and reported as zero links.
    #[test]
    fn correlate_refuses_a_zero_byte_database() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("empty.db");
        std::fs::write(&path, b"").expect("write empty file");
        let err = run(&path, &CorrelateArgs::default()).expect_err("empty db must fail");
        assert!(err.to_string().contains("non-empty file"), "{err}");
        let len = std::fs::metadata(&path).expect("stat").len();
        assert_eq!(len, 0, "the empty database was written to");
    }

    /// #272 fail-open check: a failure inside the pass is returned, not
    /// printed as a zero summary.
    #[test]
    fn correlate_errors_when_the_pass_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = seeded_file(&dir);
        Connection::open(&path)
            .expect("reopen")
            .execute("DROP TABLE pr_work_items", [])
            .expect("drop table");
        let err = run(&path, &CorrelateArgs::default()).expect_err("pass failure must fail");
        assert!(err.to_string().contains("pr_work_items"), "{err}");
    }
}
