//! Tests for [`super::pr_commit_list`] (#329) on fixture repositories built
//! with git2 in a temp dir. No network: the one fetch test uses a local path
//! as its remote.
//!
//! The fixture history (oldest first, every PR branched from `c1`):
//!
//! ```text
//! c0 - c1 - S1 - M2 - M3 - r1' - r2'      (main)
//!       |\    /    /
//!       | g1-g2   /         PR 2: merge commit, refs/pull/2/head = g2
//!       |\       /
//!       | h1 ---            PR 3: merge commit, no pull ref (M^2 fallback)
//!       |\
//!       | f1 - f2           PR 1: squash merge S1, refs/pull/1/head = f2
//!        \
//!         r1 - r2           PR 4: rebase merge (r1', r2'), refs/pull/4/head = r2
//! ```

use git2::{Oid, Repository, Signature, Time};
use rusqlite::{params, Connection};
use tempfile::TempDir;

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::pr_commit_list::{
    compute_commit_list, run, run_with, CommitList, CommitListStatus, FetchCounts, FetchIo,
    GitFetchIo, PrRow, RepoTarget, RunOptions, RunSummary, PR_COMMIT_LIST_CAP,
};
use crate::collect::errors::Result as CollectResult;
use crate::collect::git::fetch::BoundedFetch;
use crate::core::db::Database;

const SLUG: &str = "acme/widgets";

/// A fixture repository and the commits the tests name.
struct Fixture {
    _dir: TempDir,
    repo: Repository,
    clock: i64,
    c1: Oid,
    f: [Oid; 2],
    s1: Oid,
    g: [Oid; 2],
    m2: Oid,
    h1: Oid,
    m3: Oid,
    r: [Oid; 2],
    r2_rebased: Oid,
}

/// Commit `name` on `parents` at the next clock tick; touches no ref.
fn commit(repo: &Repository, clock: &mut i64, parents: &[Oid], name: &str) -> Oid {
    *clock += 60;
    let sig = Signature::new("Ada", "ada@example.com", &Time::new(*clock, 0)).expect("sig");
    let blob = repo.blob(name.as_bytes()).expect("blob");
    let mut tb = repo.treebuilder(None).expect("treebuilder");
    tb.insert(name, blob, 0o100_644).expect("insert");
    let tree = repo
        .find_tree(tb.write().expect("tree"))
        .expect("find tree");
    let parents: Vec<_> = parents
        .iter()
        .map(|p| repo.find_commit(*p).expect("parent"))
        .collect();
    let refs: Vec<&git2::Commit> = parents.iter().collect();
    repo.commit(None, &sig, &sig, name, &tree, &refs)
        .expect("commit")
}

fn set_ref(repo: &Repository, name: &str, oid: Oid) {
    repo.reference(name, oid, true, "fixture").expect("ref");
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().expect("tempdir");
        let repo = Repository::init(dir.path()).expect("init");
        let mut t = 1_700_000_000;
        let c0 = commit(&repo, &mut t, &[], "c0");
        let c1 = commit(&repo, &mut t, &[c0], "c1");
        let f1 = commit(&repo, &mut t, &[c1], "f1");
        let f2 = commit(&repo, &mut t, &[f1], "f2");
        let g1 = commit(&repo, &mut t, &[c1], "g1");
        let g2 = commit(&repo, &mut t, &[g1], "g2");
        let h1 = commit(&repo, &mut t, &[c1], "h1");
        let r1 = commit(&repo, &mut t, &[c1], "r1");
        let r2 = commit(&repo, &mut t, &[r1], "r2");
        let s1 = commit(&repo, &mut t, &[c1], "S1");
        let m2 = commit(&repo, &mut t, &[s1, g2], "M2");
        let m3 = commit(&repo, &mut t, &[m2, h1], "M3");
        let r1b = commit(&repo, &mut t, &[m3], "r1'");
        let r2b = commit(&repo, &mut t, &[r1b], "r2'");
        set_ref(&repo, "refs/heads/main", r2b);
        set_ref(&repo, "refs/pull/1/head", f2);
        set_ref(&repo, "refs/pull/2/head", g2);
        set_ref(&repo, "refs/pull/4/head", r2);
        Self {
            _dir: dir,
            repo,
            clock: t,
            c1,
            f: [f1, f2],
            s1,
            g: [g1, g2],
            m2,
            h1,
            m3,
            r: [r1, r2],
            r2_rebased: r2b,
        }
    }

    fn path(&self) -> std::path::PathBuf {
        self.repo.workdir().expect("workdir").to_path_buf()
    }

    fn compute(&self, pr: &PrRow, cap: usize) -> CommitList {
        compute_commit_list(&self.repo, self.repo.is_shallow(), pr, cap).expect("compute")
    }
}

fn merged(n: i64, merge: Oid) -> PrRow {
    PrRow {
        id: n,
        pr_number: n,
        merged: true,
        commit_shas: format!("[\"{merge}\"]"),
    }
}

fn listed(shas: &[Oid]) -> CommitList {
    CommitList {
        status: CommitListStatus::Complete,
        shas: Some(shas.iter().map(Oid::to_string).collect()),
        total: Some(shas.len() as i64),
    }
}

fn bare(status: CommitListStatus) -> CommitList {
    CommitList {
        status,
        shas: None,
        total: None,
    }
}

/// Why: a squash merge has one parent; `rev-list H --not M^1` still lists
/// the author's commits. Test: this test.
#[test]
fn squash_merge_lists_the_pull_head_commits() {
    let fx = Fixture::new();
    assert_eq!(
        fx.compute(&merged(1, fx.s1), PR_COMMIT_LIST_CAP),
        listed(&[fx.f[1], fx.f[0]])
    );
}

/// Why: a merge commit with its pull ref uses the ref as H. Test: this test.
#[test]
fn merge_commit_lists_the_pull_head_commits() {
    let fx = Fixture::new();
    assert_eq!(
        fx.compute(&merged(2, fx.m2), PR_COMMIT_LIST_CAP),
        listed(&[fx.g[1], fx.g[0]])
    );
}

/// Why: a merge commit without `refs/pull/N/head` falls back to M^2.
/// Test: this test.
#[test]
fn merge_commit_without_pull_ref_uses_the_second_parent() {
    let fx = Fixture::new();
    assert_eq!(
        fx.compute(&merged(3, fx.m3), PR_COMMIT_LIST_CAP),
        listed(&[fx.h1])
    );
}

/// Why: a rebase merge's M is the last rebased commit with one parent; the
/// original pull-head commits are listed. Test: this test.
#[test]
fn rebase_merge_lists_the_original_pull_head_commits() {
    let fx = Fixture::new();
    assert_eq!(
        fx.compute(&merged(4, fx.r2_rebased), PR_COMMIT_LIST_CAP),
        listed(&[fx.r[1], fx.r[0]])
    );
}

/// Why: a list over the cap stores the first `cap` SHAs, status `capped`,
/// and the real total. Test: this test, with cap 1 instead of 2000 commits.
#[test]
fn a_list_over_the_cap_is_capped_with_the_real_total() {
    let fx = Fixture::new();
    let got = fx.compute(&merged(1, fx.s1), 1);
    assert_eq!(
        got,
        CommitList {
            status: CommitListStatus::Capped,
            shas: Some(vec![fx.f[1].to_string()]),
            total: Some(2),
        }
    );
    // Exactly at the cap is complete.
    assert_eq!(
        fx.compute(&merged(1, fx.s1), 2).status,
        CommitListStatus::Complete
    );
}

/// Why: a single-parent merge with no pull ref has no head. Test: this test.
#[test]
fn single_parent_merge_without_pull_ref_is_head_missing() {
    let mut fx = Fixture::new();
    let squash = commit(&fx.repo, &mut fx.clock, &[fx.c1], "S5");
    assert_eq!(
        fx.compute(&merged(5, squash), PR_COMMIT_LIST_CAP),
        bare(CommitListStatus::HeadMissing)
    );
}

/// Why: no stored merge SHA, or one the clone lacks, is `merge_sha_missing`.
/// Test: this test.
#[test]
fn a_missing_or_unknown_merge_sha_is_merge_sha_missing() {
    let fx = Fixture::new();
    for commit_shas in [
        "[]",
        "not json",
        "[\"1111111111111111111111111111111111111111\"]",
    ] {
        let pr = PrRow {
            id: 1,
            pr_number: 1,
            merged: true,
            commit_shas: commit_shas.to_string(),
        };
        assert_eq!(
            fx.compute(&pr, PR_COMMIT_LIST_CAP),
            bare(CommitListStatus::MergeShaMissing),
            "{commit_shas}"
        );
    }
}

/// Why: an open or closed PR is `not_merged`, even with a pull ref.
/// Test: this test.
#[test]
fn an_unmerged_pr_is_not_merged() {
    let fx = Fixture::new();
    let pr = PrRow {
        merged: false,
        ..merged(1, fx.s1)
    };
    assert_eq!(
        fx.compute(&pr, PR_COMMIT_LIST_CAP),
        bare(CommitListStatus::NotMerged)
    );
}

/// Why: a shallow clone stores no list, never a truncated `complete` one;
/// `not_merged` still wins over it. Test: this test.
#[test]
fn a_shallow_clone_is_repo_shallow() {
    let fx = Fixture::new();
    std::fs::write(fx.repo.path().join("shallow"), format!("{}\n", fx.c1)).expect("shallow");
    let repo = Repository::open(fx.path()).expect("reopen");
    assert!(repo.is_shallow(), "fixture is shallow");
    let got = compute_commit_list(&repo, true, &merged(1, fx.s1), PR_COMMIT_LIST_CAP);
    assert_eq!(got.expect("compute"), bare(CommitListStatus::RepoShallow));
    let open = PrRow {
        merged: false,
        ..merged(1, fx.s1)
    };
    let got = compute_commit_list(&repo, true, &open, PR_COMMIT_LIST_CAP);
    assert_eq!(got.expect("compute"), bare(CommitListStatus::NotMerged));
}

// ---- run(): database writes, idempotency, failures ------------------------

fn insert_pr(conn: &Connection, slug: &str, n: i64, merge: Option<Oid>) -> i64 {
    let (state, merged_at, shas) = match merge {
        Some(m) => ("merged", Some("2024-01-02T00:00:00Z"), format!("[\"{m}\"]")),
        None => ("open", None, "[]".to_string()),
    };
    conn.execute(
        "INSERT INTO pull_requests \
         (provider, repository, pr_number, title, author, state, created_at, merged_at, \
          commit_shas) \
         VALUES ('github', ?1, ?2, 't', 'ada', ?3, '2024-01-01T00:00:00Z', ?4, ?5)",
        params![slug, n, state, merged_at, shas],
    )
    .expect("insert pr");
    conn.last_insert_rowid()
}

type Cols = (String, Option<String>, Option<String>, Option<i64>);

fn read(conn: &Connection, id: i64) -> Cols {
    conn.query_row(
        "SELECT commit_shas, pr_commit_shas, pr_commit_list_status, pr_commit_list_total \
         FROM pull_requests WHERE id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .expect("read")
}

fn set_prior(conn: &Connection, id: i64) {
    conn.execute(
        "UPDATE pull_requests SET pr_commit_shas = '[\"prior\"]', \
         pr_commit_list_status = 'complete', pr_commit_list_total = 1 WHERE id = ?1",
        [id],
    )
    .expect("prior");
}

fn prior(commit_shas: &str) -> Cols {
    (
        commit_shas.to_string(),
        Some("[\"prior\"]".to_string()),
        Some("complete".to_string()),
        Some(1),
    )
}

fn target(name: &str, path: std::path::PathBuf, slug: &str) -> RepoTarget {
    RepoTarget {
        name: name.to_string(),
        path,
        slug: slug.to_string(),
        fetch_timeout: None,
    }
}

fn offline() -> RunOptions {
    RunOptions {
        fetch: false,
        ..RunOptions::default()
    }
}

/// Why: #329 criterion 4 — a re-run with unchanged refs changes 0 rows, and
/// `commit_shas` is never written. Test: this test.
#[test]
fn a_rerun_with_unchanged_refs_changes_no_rows() {
    let fx = Fixture::new();
    let db = Database::open_in_memory().expect("db");
    let conn = db.connection();
    let squash = insert_pr(conn, SLUG, 1, Some(fx.s1));
    insert_pr(conn, SLUG, 3, Some(fx.m3));
    insert_pr(conn, SLUG, 8, None);
    let targets = [target("widgets", fx.path(), SLUG)];

    let first = run(conn, &targets, &offline());
    assert_eq!(first.rows_changed, 3);
    assert_eq!(first.prs_examined, 3);
    assert_eq!(first.by_status.get(&CommitListStatus::Complete), Some(&2));
    assert_eq!(first.by_status.get(&CommitListStatus::NotMerged), Some(&1));
    let shas = serde_json::to_string(&[fx.f[1].to_string(), fx.f[0].to_string()]).expect("json");
    assert_eq!(
        read(conn, squash),
        (
            format!("[\"{}\"]", fx.s1),
            Some(shas),
            Some("complete".to_string()),
            Some(2)
        )
    );

    let second = run(conn, &targets, &offline());
    assert_eq!(second.rows_changed, 0, "unchanged refs change no rows");
    assert_eq!(second.by_status, first.by_status);
}

/// Why: Fail-Open Check — a repository that cannot be opened is skipped with
/// its rows' prior values kept, and the other repositories still run.
/// Test: this test.
#[test]
fn a_failed_repo_keeps_prior_values_and_others_run() {
    let fx = Fixture::new();
    let db = Database::open_in_memory().expect("db");
    let conn = db.connection();
    let bad = insert_pr(conn, "acme/gone", 1, Some(fx.s1));
    set_prior(conn, bad);
    let good = insert_pr(conn, SLUG, 2, Some(fx.m2));
    let missing = fx.path().join("no-such-clone");
    let targets = [
        target("gone", missing, "acme/gone"),
        target("widgets", fx.path(), SLUG),
    ];

    let summary = run(conn, &targets, &offline());
    assert_eq!(summary.failed_repos.len(), 1);
    assert_eq!(summary.failed_repos[0].0, "gone");
    assert_eq!(summary.repos_processed, 1);
    assert_eq!(read(conn, bad), prior(&format!("[\"{}\"]", fx.s1)));
    assert_eq!(read(conn, good).2.as_deref(), Some("complete"));
    assert!(
        summary.render().contains("1 repo(s) failed"),
        "{}",
        summary.render()
    );
}

/// Why: #335 criterion 2 — a failed pull-head fetch falls back to local refs
/// and is counted, rather than failing the repository. Test: this test.
#[test]
fn a_failed_fetch_falls_back_to_local_refs() {
    let fx = Fixture::new();
    fx.repo
        .remote("origin", "/nonexistent/tga-329-remote")
        .expect("remote");
    let db = Database::open_in_memory().expect("db");
    let conn = db.connection();
    let id = insert_pr(conn, SLUG, 1, Some(fx.s1));

    let summary = run(
        conn,
        &[target("widgets", fx.path(), SLUG)],
        &RunOptions::default(),
    );
    assert!(summary.failed_repos.is_empty(), "{summary:?}");
    assert_eq!(summary.repos_processed, 1);
    let want = FetchCounts {
        failed: 1,
        ..FetchCounts::default()
    };
    assert_eq!(summary.fetch, want);
    assert_eq!(read(conn, id).2.as_deref(), Some("complete"));
}

/// Why: #335 criterion 4 — in the 12-21 weekly one stuck fetch per repository
/// used up the step budget after 7 of 482 repositories.
/// What: the first repository's `origin` is a loopback listener that accepts
/// connections and never answers; the second fetches from a local path. With
/// a 1 s deadline the first fetch must time out, fall back to local refs, and
/// the second repository must still be fetched and written, well inside the
/// 30 s watchdog. No network: both remotes are local.
/// Test: this test itself.
#[test]
fn a_stalled_fetch_times_out_and_later_repos_run() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("local addr").port();
    // Holds every accepted connection open without replying. The thread ends
    // with the test process; it owns only the listener and its sockets.
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            held.push(stream);
        }
    });
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let fx = Fixture::new();
        let stalled_dir = TempDir::new().expect("tempdir");
        let stalled = Repository::init(stalled_dir.path()).expect("init stalled");
        let url = format!("http://127.0.0.1:{port}/acme/stalled.git");
        stalled.remote("origin", &url).expect("remote");
        let clone_dir = TempDir::new().expect("tempdir");
        let clone = Repository::init(clone_dir.path()).expect("init clone");
        clone
            .remote("origin", fx.path().to_str().expect("utf-8 path"))
            .expect("remote");
        crate::collect::git::fetch::fetch_remote(&clone, "origin", None).expect("branch fetch");

        let db = Database::open_in_memory().expect("db");
        let conn = db.connection();
        insert_pr(conn, "acme/stalled", 1, Some(fx.s1));
        let later = insert_pr(conn, SLUG, 1, Some(fx.s1));
        let opts = RunOptions {
            fetch_deadline: Duration::from_secs(1),
            ..RunOptions::default()
        };
        let targets = [
            target("stalled", stalled_dir.path().to_path_buf(), "acme/stalled"),
            target("widgets", clone_dir.path().to_path_buf(), SLUG),
        ];
        let started = Instant::now();
        let summary = run(conn, &targets, &opts);
        let elapsed = started.elapsed();
        let status = read(conn, later).2;
        let _ = tx.send((summary, elapsed, status));
    });
    let (summary, elapsed, status) = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("run hung past 30 s: the per-repository fetch deadline did not fire");
    let want = FetchCounts {
        fetched: 1,
        timed_out: 1,
        ..FetchCounts::default()
    };
    assert_eq!(summary.fetch, want, "{summary:?}");
    assert_eq!(summary.repos_processed, 2, "{summary:?}");
    assert!(summary.failed_repos.is_empty(), "{summary:?}");
    assert_eq!(status.as_deref(), Some("complete"));
    assert!(elapsed < Duration::from_secs(10), "took {elapsed:?}");
    assert!(
        summary
            .render()
            .contains("fetch: 1 fetched, 1 timed out, 0 failed, 0 skipped"),
        "{}",
        summary.render()
    );
}

/// Why: Fail-Open Check — a PR whose write fails keeps its prior values and
/// the other PRs of the repository are still written. Test: this test.
#[test]
fn a_failed_write_keeps_prior_values_and_others_run() {
    let fx = Fixture::new();
    let db = Database::open_in_memory().expect("db");
    let conn = db.connection();
    let ok = insert_pr(conn, SLUG, 1, Some(fx.s1));
    let blocked = insert_pr(conn, SLUG, 2, Some(fx.m2));
    set_prior(conn, blocked);
    conn.execute_batch(
        "CREATE TRIGGER block_pr2 BEFORE UPDATE OF pr_commit_shas ON pull_requests \
         WHEN NEW.pr_number = 2 BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
    )
    .expect("trigger");

    let summary = run(conn, &[target("widgets", fx.path(), SLUG)], &offline());
    assert_eq!(summary.failed_prs, 1);
    assert!(summary.failed_repos.is_empty());
    assert_eq!(read(conn, blocked), prior(&format!("[\"{}\"]", fx.m2)));
    assert_eq!(read(conn, ok).2.as_deref(), Some("complete"));
}

/// Why: Fail-Open Check — a PR whose computation fails (a pull ref that does
/// not peel to a commit) keeps its prior values. Test: this test.
#[test]
fn a_failed_computation_keeps_prior_values() {
    let fx = Fixture::new();
    let blob = fx.repo.blob(b"not a commit").expect("blob");
    set_ref(&fx.repo, "refs/pull/2/head", blob);
    let db = Database::open_in_memory().expect("db");
    let conn = db.connection();
    let id = insert_pr(conn, SLUG, 2, Some(fx.m2));
    set_prior(conn, id);

    let summary = run(conn, &[target("widgets", fx.path(), SLUG)], &offline());
    assert_eq!(summary.failed_prs, 1, "{summary:?}");
    assert_eq!(read(conn, id), prior(&format!("[\"{}\"]", fx.m2)));
}

/// Why: #329 criterion 2 — pull heads land in `refs/pull/*/head`, never in
/// `refs/remotes/origin/*`, and the fetched head is then used.
/// Test: this test, with a local path as `origin`.
#[test]
fn fetch_writes_pull_heads_outside_remote_tracking_refs() {
    let fx = Fixture::new();
    let clone_dir = TempDir::new().expect("tempdir");
    let clone = Repository::init(clone_dir.path()).expect("init clone");
    clone
        .remote("origin", fx.path().to_str().expect("utf-8 path"))
        .expect("remote");
    // The branch fetch `tga collect` does, so the merge commit is present.
    crate::collect::git::fetch::fetch_remote(&clone, "origin", None).expect("branch fetch");
    assert!(clone.find_commit(fx.s1).is_ok(), "merge commit fetched");
    assert!(clone.find_reference("refs/pull/1/head").is_err());

    let db = Database::open_in_memory().expect("db");
    let conn = db.connection();
    let id = insert_pr(conn, SLUG, 1, Some(fx.s1));
    let summary = run(
        conn,
        &[target("widgets", clone_dir.path().to_path_buf(), SLUG)],
        &RunOptions::default(),
    );
    assert!(summary.failed_repos.is_empty(), "{summary:?}");

    let head = clone.find_reference("refs/pull/1/head").expect("pull head");
    assert_eq!(head.target(), Some(fx.f[1]));
    let leaked: Vec<String> = clone
        .references()
        .expect("refs")
        .flatten()
        .filter_map(|r| r.name().map(str::to_string))
        .filter(|n| n.starts_with("refs/remotes/") && n.contains("pull"))
        .collect();
    assert!(leaked.is_empty(), "pull heads leaked: {leaked:?}");
    assert_eq!(read(conn, id).2.as_deref(), Some("complete"));
}

/// Why: #329 review — a pull ref absent locally may still exist upstream, so
/// without a successful fetch a stored `complete` list is never replaced by
/// `head_missing`. Test: this test (fails against a9efdd1).
#[test]
fn without_a_fetch_head_missing_keeps_a_stored_list() {
    let fx = Fixture::new();
    let db = Database::open_in_memory().expect("db");
    let conn = db.connection();
    let id = insert_pr(conn, SLUG, 1, Some(fx.s1));
    let targets = [target("widgets", fx.path(), SLUG)];
    run(conn, &targets, &offline());
    let before = read(conn, id);
    assert_eq!(before.2.as_deref(), Some("complete"));

    fx.repo
        .find_reference("refs/pull/1/head")
        .expect("ref")
        .delete()
        .expect("delete ref");
    run(conn, &targets, &offline());
    assert_eq!(read(conn, id), before, "the stored list survives");
}

/// Why: Architect ruling (option B) — after a full run without `--repo`,
/// no merged PR is left NULL; `no_clone` covers other repos and providers,
/// never replaces a stored list, and a re-run changes 0 rows.
/// Test: this test.
#[test]
fn no_clone_leaves_no_merged_pr_unresolved() {
    use super::pr_commit_list::{count_unresolved_merged, mark_no_clone};
    let fx = Fixture::new();
    let db = Database::open_in_memory().expect("db");
    let conn = db.connection();
    let local = insert_pr(conn, SLUG, 1, Some(fx.s1));
    let other = insert_pr(conn, "acme/elsewhere", 2, Some(fx.m2));
    let kept = insert_pr(conn, "acme/elsewhere", 3, Some(fx.m3));
    set_prior(conn, kept);
    let open = insert_pr(conn, "acme/elsewhere", 4, None);
    let bitbucket = insert_pr(conn, SLUG, 5, Some(fx.s1));
    conn.execute(
        "UPDATE pull_requests SET provider = 'bitbucket' WHERE id = ?1",
        [bitbucket],
    )
    .expect("provider");
    assert_eq!(count_unresolved_merged(conn).expect("count"), 3);

    let covered = vec!["ACME/widgets".to_string()];
    let mut summary = run(conn, &[target("widgets", fx.path(), SLUG)], &offline());
    mark_no_clone(conn, &covered, &mut summary).expect("mark");
    assert_eq!(count_unresolved_merged(conn).expect("count"), 0);
    assert_eq!(summary.by_status.get(&CommitListStatus::NoClone), Some(&2));
    assert_eq!(summary.lists_kept, 1);
    assert_eq!(read(conn, local).2.as_deref(), Some("complete"));
    for id in [other, bitbucket] {
        let row = read(conn, id);
        assert_eq!(
            (row.1, row.2.as_deref(), row.3),
            (None, Some("no_clone"), None)
        );
    }
    assert_eq!(read(conn, kept), prior(&format!("[\"{}\"]", fx.m3)));
    assert_eq!(
        read(conn, open).2,
        None,
        "an unmerged PR outside a clone stays NULL"
    );

    let mut again = run(conn, &[target("widgets", fx.path(), SLUG)], &offline());
    mark_no_clone(conn, &covered, &mut again).expect("mark again");
    assert_eq!(again.rows_changed, 0, "a re-run changes no rows");
    assert!(again.render().contains("no_clone"), "{}", again.render());
}

/// A loopback `http://` URL whose listener accepts every connection and never
/// replies. The listener thread ends with the test process.
fn stalled_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("local addr").port();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            held.push(stream);
        }
    });
    format!("http://127.0.0.1:{port}/acme/stalled.git")
}

/// Store a list offline, delete `refs/pull/1/head`, point `origin` at
/// `remote`, and run with `opts`. Returns the stored row before and after the
/// second run, and that run's summary.
fn rerun_with_missing_pull_ref(remote: &str, opts: &RunOptions) -> (Cols, Cols, RunSummary) {
    let fx = Fixture::new();
    let db = Database::open_in_memory().expect("db");
    let conn = db.connection();
    let id = insert_pr(conn, SLUG, 1, Some(fx.s1));
    let targets = [target("widgets", fx.path(), SLUG)];
    run(conn, &targets, &offline());
    let before = read(conn, id);
    fx.repo
        .find_reference("refs/pull/1/head")
        .expect("ref")
        .delete()
        .expect("delete ref");
    fx.repo.remote("origin", remote).expect("remote");
    let summary = run(conn, &targets, opts);
    (before, read(conn, id), summary)
}

/// Why: #335 review — a failed fetch falls back to local refs, so a pull ref
/// missing locally must not turn a stored `complete` list into
/// `head_missing`: only a successful fetch may downgrade it.
/// Test: this test (fails when the `Failed` arm sets `fetched = true`).
#[test]
fn a_failed_fetch_keeps_a_stored_list() {
    let (before, after, summary) =
        rerun_with_missing_pull_ref("/nonexistent/tga-335-remote", &RunOptions::default());
    assert_eq!(before.2.as_deref(), Some("complete"));
    assert_eq!(after, before, "the stored list survives a failed fetch");
    assert_eq!(summary.lists_kept, 1, "{summary:?}");
    assert_eq!(summary.fetch.failed, 1, "{summary:?}");
}

/// Why: #335 review — the same guard for a fetch that hits the deadline.
/// What: `origin` is a loopback listener that never replies; the deadline is
/// 1 s and a 30 s watchdog catches a hang.
/// Test: this test (fails when the `TimedOut` arm sets `fetched = true`).
#[test]
fn a_timed_out_fetch_keeps_a_stored_list() {
    let url = stalled_url();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let opts = RunOptions {
            fetch_deadline: Duration::from_secs(1),
            ..RunOptions::default()
        };
        let _ = tx.send(rerun_with_missing_pull_ref(&url, &opts));
    });
    let (before, after, summary) = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("run hung past 30 s: the fetch deadline did not fire");
    assert_eq!(before.2.as_deref(), Some("complete"));
    assert_eq!(after, before, "the stored list survives a timed-out fetch");
    assert_eq!(summary.lists_kept, 1, "{summary:?}");
    assert_eq!(summary.fetch.timed_out, 1, "{summary:?}");
}

// ---- run(): fetch retries (#351) -------------------------------------------

const EOF: &str = "unexpected EOF; class=Http (34)";
const SOCKET_TIMEOUT: &str = "failed to connect to host: Operation timed out; class=Net (12)";
const LIMIT: Duration = Duration::from_secs(120);

/// One scripted attempt.
enum Step {
    /// Take this many seconds, then fail with this text.
    Fail(u64, &'static str),
    /// Use up all the time the attempt was given, then time out with this text.
    UseAll(&'static str),
    /// Do the real fetch.
    Real,
}

/// A [`FetchIo`] with scripted attempts and a clock that only the script and
/// the recorded sleeps advance.
struct ScriptedIo {
    script: RefCell<VecDeque<Step>>,
    base: Instant,
    elapsed: Cell<Duration>,
    /// Added to every sleep, as a late wake-up would.
    oversleep: Duration,
    /// The time each attempt was given.
    given: RefCell<Vec<Duration>>,
    sleeps: RefCell<Vec<Duration>>,
}

impl ScriptedIo {
    fn new(script: impl IntoIterator<Item = Step>) -> Self {
        Self {
            script: RefCell::new(script.into_iter().collect()),
            base: Instant::now(),
            elapsed: Cell::new(Duration::ZERO),
            oversleep: Duration::ZERO,
            given: RefCell::new(Vec::new()),
            sleeps: RefCell::new(Vec::new()),
        }
    }

    fn advance(&self, by: Duration) {
        self.elapsed.set(self.elapsed.get() + by);
    }

    fn attempts(&self) -> usize {
        self.given.borrow().len()
    }
}

impl FetchIo for ScriptedIo {
    fn attempt(
        &self,
        repo: &Repository,
        target: &RepoTarget,
        opts: &RunOptions,
        left: Duration,
    ) -> CollectResult<BoundedFetch> {
        self.given.borrow_mut().push(left);
        let step = self.script.borrow_mut().pop_front();
        match step.expect("an attempt the script does not allow") {
            Step::Fail(secs, error) => {
                self.advance(Duration::from_secs(secs));
                Ok(BoundedFetch::Failed {
                    error: error.to_string(),
                })
            }
            Step::UseAll(error) => {
                self.advance(left);
                Ok(BoundedFetch::TimedOut {
                    error: error.to_string(),
                })
            }
            Step::Real => GitFetchIo.attempt(repo, target, opts, left),
        }
    }

    fn now(&self) -> Instant {
        self.base + self.elapsed.get()
    }

    fn sleep(&self, delay: Duration) {
        self.sleeps.borrow_mut().push(delay);
        self.advance(delay + self.oversleep);
    }
}

/// Run one repository over `io` whose pull ref is missing locally and whose row
/// holds a `complete` list. Asserts the list survived; returns the summary.
fn run_failing_fetch(io: &ScriptedIo) -> RunSummary {
    let fx = Fixture::new();
    fx.repo
        .find_reference("refs/pull/1/head")
        .expect("ref")
        .delete()
        .expect("delete ref");
    let db = Database::open_in_memory().expect("db");
    let conn = db.connection();
    let id = insert_pr(conn, SLUG, 1, Some(fx.s1));
    set_prior(conn, id);
    let summary = run_with(
        conn,
        &[target("widgets", fx.path(), SLUG)],
        &RunOptions::default(),
        io,
    );
    assert_eq!(read(conn, id), prior(&format!("[\"{}\"]", fx.s1)));
    assert_eq!(summary.lists_kept, 1, "{summary:?}");
    assert!(!summary.has_failures(), "{summary:?}");
    summary
}

fn failed_count(n: usize) -> FetchCounts {
    FetchCounts {
        failed: n,
        ..FetchCounts::default()
    }
}

/// Why: #351 criterion 1 — one dropped transfer used to cost the repository
/// its fetch. What: the first attempt fails with the EOF of the incident, the
/// second really fetches from a local path; the list needs the fetched pull
/// ref. Test: this test (fails with a single attempt).
#[test]
fn an_eof_then_a_success_stores_the_list() {
    let fx = Fixture::new();
    let clone_dir = TempDir::new().expect("tempdir");
    let clone = Repository::init(clone_dir.path()).expect("init clone");
    clone
        .remote("origin", fx.path().to_str().expect("utf-8 path"))
        .expect("remote");
    crate::collect::git::fetch::fetch_remote(&clone, "origin", None).expect("branch fetch");
    let db = Database::open_in_memory().expect("db");
    let conn = db.connection();
    let id = insert_pr(conn, SLUG, 1, Some(fx.s1));

    let io = ScriptedIo::new([Step::Fail(5, EOF), Step::Real]);
    let summary = run_with(
        conn,
        &[target("widgets", clone_dir.path().to_path_buf(), SLUG)],
        &RunOptions::default(),
        &io,
    );
    let want = FetchCounts {
        fetched: 1,
        ..FetchCounts::default()
    };
    assert_eq!(summary.fetch, want, "{summary:?}");
    let row = read(conn, id);
    assert_eq!(row.2.as_deref(), Some("complete"));
    assert_eq!(row.3, Some(2));
    assert_eq!(io.attempts(), 2);
}

/// Why: #351 criterion 2 — an authentication error fails the same way every
/// time. Test: this test.
#[test]
fn an_authentication_error_gets_one_attempt() {
    let io = ScriptedIo::new([Step::Fail(
        1,
        "remote authentication required but no callback set; class=Http (34); code=Auth (-16)",
    )]);
    let summary = run_failing_fetch(&io);
    assert_eq!(summary.fetch, failed_count(1));
    assert_eq!(io.attempts(), 1);
    assert!(io.sleeps.borrow().is_empty());
}

/// Why: #351 criterion 3 — the per-repository deadline bounds the attempts and
/// the waits together. What: three EOFs of 5 s each; every attempt is given
/// exactly what the earlier attempts and waits left.
/// Test: this test (fails with a single attempt, or with a fresh deadline per
/// attempt).
#[test]
fn attempts_and_waits_stay_inside_the_deadline() {
    let io = ScriptedIo::new([Step::Fail(5, EOF), Step::Fail(5, EOF), Step::Fail(5, EOF)]);
    let summary = run_failing_fetch(&io);
    assert_eq!(summary.fetch, failed_count(1));
    let sleeps = io.sleeps.borrow();
    assert_eq!(sleeps.len(), 2);
    let five = Duration::from_secs(5);
    let second = LIMIT - five - sleeps[0];
    let third = second - five - sleeps[1];
    assert_eq!(*io.given.borrow(), [LIMIT, second, third]);
    assert!(io.elapsed.get() <= LIMIT);
}

/// Why: #351 criterion 3 — a used-up deadline gets no retry, although the
/// retryable patterns include "timed out", and no wait starts that an attempt
/// could not follow. Test: this test (fails when the deadline check is gone).
#[test]
fn a_used_up_deadline_gets_no_retry() {
    let timed_out = FetchCounts {
        timed_out: 1,
        ..FetchCounts::default()
    };
    // The first attempt uses the whole deadline.
    let io = ScriptedIo::new([Step::UseAll(SOCKET_TIMEOUT)]);
    assert_eq!(run_failing_fetch(&io).fetch, timed_out);
    assert_eq!(io.attempts(), 1);
    assert!(io.sleeps.borrow().is_empty());

    // The second attempt uses what the first one and the wait left.
    let io = ScriptedIo::new([Step::Fail(50, EOF), Step::UseAll(SOCKET_TIMEOUT)]);
    assert_eq!(run_failing_fetch(&io).fetch, timed_out);
    assert_eq!(io.attempts(), 2);
    assert_eq!(io.sleeps.borrow().len(), 1);
    assert_eq!(io.elapsed.get(), LIMIT);

    // One second is left, less than the shortest wait (2 s).
    let io = ScriptedIo::new([Step::Fail(119, EOF)]);
    assert_eq!(run_failing_fetch(&io).fetch, failed_count(1));
    assert_eq!(io.attempts(), 1);
    assert!(io.sleeps.borrow().is_empty());

    // The wait itself overruns the deadline.
    let mut io = ScriptedIo::new([Step::Fail(5, EOF)]);
    io.oversleep = LIMIT;
    assert_eq!(run_failing_fetch(&io).fetch, failed_count(1));
    assert_eq!(io.attempts(), 1);
}

/// Why: #351 — one budget per run, so a dead network does not add retries to
/// every repository. What: 11 repositories that always fail; the first 10 use
/// 3 attempts each, the last one attempt. Test: this test.
#[test]
fn one_retry_budget_covers_the_run() {
    let fx = Fixture::new();
    let db = Database::open_in_memory().expect("db");
    let targets = vec![target("widgets", fx.path(), SLUG); 11];
    let io = ScriptedIo::new((0..31).map(|_| Step::Fail(1, EOF)));
    let summary = run_with(db.connection(), &targets, &RunOptions::default(), &io);
    assert_eq!(summary.fetch, failed_count(11));
    assert_eq!(io.attempts(), 31);
}
