//! `tga correlate` through the binary (#272): the dispatch in `main` and the
//! exit codes a scheduled job reads.
//!
//! Why: the command function's tests cannot see whether `main` routes the verb
//! through the shared, file-creating open; these runs can.

use std::process::Command;

use tga::core::db::Database;

const BIN: &str = env!("CARGO_BIN_EXE_tga");

fn correlate(db: &std::path::Path) -> std::process::Output {
    Command::new(BIN)
        .arg("--config")
        .arg(db.with_file_name("absent-config.yaml"))
        .arg("--database")
        .arg(db)
        .arg("correlate")
        .output()
        .expect("spawn tga")
}

/// #272: a missing database exits non-zero, prints no summary and is not
/// created.
#[test]
fn correlate_exits_non_zero_on_a_missing_database() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("absent.db");
    let out = correlate(&db);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!out.status.success(), "exit 0 on a missing db:\n{stdout}");
    assert!(!stdout.contains("correlated"), "summary printed:\n{stdout}");
    assert!(!db.exists(), "tga correlate created the database");
}

/// #272: an existing database exits 0 with the one-line summary.
#[test]
fn correlate_exits_zero_with_a_summary() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("tga.db");
    drop(Database::open(&db).expect("create db"));
    let out = correlate(&db);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "tga correlate failed:\n{stderr}");
    assert!(
        stdout.starts_with("correlated 0 commit(s): ") && stdout.contains("0 PR links"),
        "{stdout}"
    );
}
