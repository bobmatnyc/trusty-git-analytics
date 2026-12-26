//! Tests for the GitHub REST client, repo resolver, and payload types.
//!
//! Loaded via `#[cfg(test)] #[path = "client_tests.rs"] mod tests;` in `client.rs`.

use std::path::PathBuf;

use chrono::Utc;
use rusqlite::params;

use crate::collect::errors::CollectError;
use crate::collect::github::repo_resolver::{
    extract_owner_repo_from_url, parse_slug, resolve_github_repos,
};
use crate::collect::github::types::{ApiPull, GitHubIssue, GitHubPrCommit, GitHubReview};
use crate::core::config::{GithubConfig, RepositoryConfig};
use crate::core::db::Database;
use crate::core::models::{PrState, PullRequest};

use super::{commit_shas_for_pull, GitHubClient};

/// Build a minimal, fully-populated [`PullRequest`] for upsert-guard tests.
fn sample_pr(repository: &str, pr_number: u64, state: PrState, fetched_at: &str) -> PullRequest {
    PullRequest {
        id: 0,
        pr_number,
        repository: repository.to_string(),
        title: "T".to_string(),
        author: "octocat".to_string(),
        state,
        created_at: Utc::now(),
        merged_at: None,
        commit_shas: "[]".to_string(),
        fetched_at: fetched_at.to_string(),
        head_ref: Some("feature/PROJ-1-thing".to_string()),
        body_ticket_id: Some("#42".to_string()),
        updated_at: None,
    }
}

fn gh(repo: Option<&str>, org: Option<&str>) -> GithubConfig {
    GithubConfig {
        token: None,
        org: org.map(str::to_string),
        orgs: vec![],
        discover_orgs: false,
        repo: repo.map(str::to_string),
        fetch_prs: true,
        fetch_pr_reviews: true,
        review_fetch_concurrency: 1,
        review_fetch_max_prs: 0,
        progress_log_every: 0,
        ticket_regex: None,
        fetch_on_reference: false,
        work_items_unavailable: None,
    }
}

fn repo_cfg(path: &str, name: Option<&str>, org: Option<&str>) -> RepositoryConfig {
    RepositoryConfig {
        path: PathBuf::from(path),
        name: name.map(str::to_string),
        org: org.map(str::to_string),
        ..Default::default()
    }
}

/// Confirm that the wire shape returned by the GitHub Issues API
/// deserializes into `GitHubIssue` exactly.
///
/// Why: protects against silent schema drift if GitHub renames or
/// nests one of the fields we depend on.
/// What: parses a representative JSON document.
/// Test: assert that all six fields round-trip with expected values.
#[test]
fn github_issue_deserializes_full_payload() {
    let json = r#"{
        "number": 42,
        "title": "Crash on startup",
        "state": "open",
        "html_url": "https://github.com/o/r/issues/42",
        "labels": [
            {"name": "bug"},
            {"name": "high-priority"}
        ],
        "body": "Stack trace: ..."
    }"#;
    let issue: GitHubIssue = serde_json::from_str(json).expect("parses");
    assert_eq!(issue.number, 42);
    assert_eq!(issue.title, "Crash on startup");
    assert_eq!(issue.state, "open");
    assert_eq!(issue.html_url, "https://github.com/o/r/issues/42");
    assert_eq!(issue.labels.len(), 2);
    assert_eq!(issue.labels[0].name, "bug");
    assert_eq!(issue.labels[1].name, "high-priority");
    assert_eq!(issue.body.as_deref(), Some("Stack trace: ..."));
}

/// `body` and `labels` may be missing — GitHub omits empty arrays in
/// some response shapes. Confirm the deserializer tolerates that.
///
/// Why: serde defaults must apply, otherwise real API responses fail to parse.
/// What: parses a minimal JSON document missing the optional fields.
/// Test: assert defaults for `labels` (empty) and `body` (`None`).
#[test]
fn github_issue_tolerates_missing_optional_fields() {
    let json = r#"{
        "number": 7,
        "title": "Q",
        "state": "closed",
        "html_url": "https://github.com/o/r/issues/7"
    }"#;
    let issue: GitHubIssue = serde_json::from_str(json).expect("parses");
    assert_eq!(issue.number, 7);
    assert!(issue.labels.is_empty());
    assert!(issue.body.is_none());
}

/// Verify the wire shape of a PR review payload deserializes correctly.
///
/// Why: `submitted_at` may be `null` for pending reviews and `user`
/// may be absent for deleted accounts — both must tolerate absence.
/// What: parses a representative reviews JSON document.
/// Test: assert state, user.login, and optional fields parse as expected.
#[test]
fn github_review_deserializes() {
    let json = r#"{
        "id": 12345,
        "state": "APPROVED",
        "user": {"login": "octocat"},
        "submitted_at": "2024-01-01T00:00:00Z"
    }"#;
    let r: GitHubReview = serde_json::from_str(json).expect("parses");
    assert_eq!(r.id, 12345);
    assert_eq!(r.state, "APPROVED");
    assert_eq!(r.user.as_ref().map(|u| u.login.as_str()), Some("octocat"));
    assert_eq!(r.submitted_at.as_deref(), Some("2024-01-01T00:00:00Z"));

    // Missing optional fields tolerated.
    let pending = r#"{"id": 1, "state": "PENDING"}"#;
    let r2: GitHubReview = serde_json::from_str(pending).expect("parses pending");
    assert!(r2.user.is_none());
    assert!(r2.submitted_at.is_none());
}

/// Verify the wire shape of a PR commit payload deserializes correctly.
///
/// Why: PR commit responses nest the message and author under a `commit`
/// object — the flat git2 shape doesn't apply here.
/// What: parses a representative `/pulls/{n}/commits` element.
/// Test: assert sha, message, and author fields all extract.
#[test]
fn github_pr_commit_deserializes() {
    let json = r#"{
        "sha": "deadbeefcafebabe",
        "commit": {
            "message": "feat: do the thing",
            "author": {
                "name": "Ada Lovelace",
                "email": "ada@example.com",
                "date": "2024-01-01T00:00:00Z"
            }
        }
    }"#;
    let c: GitHubPrCommit = serde_json::from_str(json).expect("parses");
    assert_eq!(c.sha, "deadbeefcafebabe");
    assert_eq!(c.commit.message, "feat: do the thing");
    let author = c.commit.author.expect("author present");
    assert_eq!(author.name, "Ada Lovelace");
    assert_eq!(author.email, "ada@example.com");
    assert_eq!(author.date.as_deref(), Some("2024-01-01T00:00:00Z"));
}

// -----------------------------------------------------------------------
// Issue #87: multi-repo / org-wide resolution
// -----------------------------------------------------------------------

/// Why: `github.repo: owner/name` is the simplest case and must short-
/// circuit resolution to a single-entry list regardless of what's in
/// `repositories[]`.
/// What: passes a single slug, asserts a one-element vec.
/// Test: exact `(owner, repo)` parsed.
#[test]
fn resolve_github_repos_single_repo_mode() {
    let cfg = gh(Some("acme/widget"), None);
    let repos = resolve_github_repos(&cfg, &[]).expect("resolve");
    assert_eq!(repos, vec![("acme".to_string(), "widget".to_string())]);
}

/// Why: when `github.repo` is unset, an `org`-only config must drive
/// resolution from `repositories[]` (path basename + `github.org`).
/// What: two repos with no explicit `org:` field, `github.org=acme`.
/// Test: both pairs returned with `acme` as owner.
#[test]
fn resolve_github_repos_org_mode_uses_path_basename() {
    let cfg = gh(None, Some("acme"));
    let repos = vec![
        repo_cfg("/tmp/widget", None, None),
        repo_cfg("/tmp/gadget", None, None),
    ];
    let resolved = resolve_github_repos(&cfg, &repos).expect("resolve");
    assert_eq!(
        resolved,
        vec![
            ("acme".to_string(), "widget".to_string()),
            ("acme".to_string(), "gadget".to_string()),
        ]
    );
}

/// Why: per-repo `org:` should override `github.org` for that entry.
/// What: mix one repo with its own `org` and one without.
/// Test: first uses per-repo owner, second falls back to `github.org`.
#[test]
fn resolve_github_repos_per_repo_org_overrides() {
    let cfg = gh(None, Some("default-org"));
    let repos = vec![
        repo_cfg("/tmp/alpha", None, Some("specific-org")),
        repo_cfg("/tmp/beta", None, None),
    ];
    let resolved = resolve_github_repos(&cfg, &repos).expect("resolve");
    assert_eq!(
        resolved,
        vec![
            ("specific-org".to_string(), "alpha".to_string()),
            ("default-org".to_string(), "beta".to_string()),
        ]
    );
}

/// Why: explicit `name:` on a repo entry must be preferred over the path
/// basename so renames and non-canonical directory layouts work.
/// What: repo with mismatched path and `name`.
/// Test: resolved name follows the explicit `name`.
#[test]
fn resolve_github_repos_uses_explicit_name() {
    let cfg = gh(None, Some("acme"));
    let repos = vec![repo_cfg(
        "/tmp/some-random-clone-dir",
        Some("real-repo-name"),
        None,
    )];
    let resolved = resolve_github_repos(&cfg, &repos).expect("resolve");
    assert_eq!(
        resolved,
        vec![("acme".to_string(), "real-repo-name".to_string())]
    );
}

/// Why: with neither `github.repo` nor `github.org` (and no remote we
/// can read for these synthetic paths), resolution must yield an empty
/// vec so the caller can skip PR fetching gracefully.
/// What: empty github config + repos with no `org:` and unreadable paths.
/// Test: empty result.
#[test]
fn resolve_github_repos_returns_empty_when_unresolvable() {
    let cfg = gh(None, None);
    let repos = vec![repo_cfg("/tmp/no-such-clone", None, None)];
    let resolved = resolve_github_repos(&cfg, &repos).expect("resolve");
    assert!(resolved.is_empty(), "got: {resolved:?}");
}

/// Why: with totally empty inputs, resolution must be a clean no-op.
/// What: no github config slugs, no repositories.
/// Test: empty result.
#[test]
fn resolve_github_repos_empty_inputs() {
    let cfg = gh(None, None);
    let resolved = resolve_github_repos(&cfg, &[]).expect("resolve");
    assert!(resolved.is_empty());
}

/// Why: duplicate `(owner, repo)` pairs in `repositories[]` (e.g. same
/// clone listed twice) must dedupe so the fetcher doesn't double-pull.
/// What: two entries that resolve to the same owner/name.
/// Test: deduped to one element.
#[test]
fn resolve_github_repos_deduplicates() {
    let cfg = gh(None, Some("acme"));
    let repos = vec![
        repo_cfg("/clone-a/widget", None, None),
        repo_cfg("/clone-b/widget", None, None),
    ];
    let resolved = resolve_github_repos(&cfg, &repos).expect("resolve");
    assert_eq!(resolved, vec![("acme".to_string(), "widget".to_string())]);
}

/// Why: the multi-repo constructor must validate non-empty input — an
/// empty list represents a programmer error from the orchestrator.
/// What: call `new_for_prs` with `vec![]`.
/// Test: returns `CollectError::Config`.
#[test]
fn new_for_prs_rejects_empty_repos() {
    let cfg = gh(None, None);
    match GitHubClient::new_for_prs(&cfg, vec![]) {
        Ok(_) => panic!("expected error for empty repos"),
        Err(CollectError::Config(msg)) => {
            assert!(msg.contains("at least one"), "unexpected msg: {msg}")
        }
        Err(other) => panic!("unexpected error variant: {other:?}"),
    }
}

/// Why: `new_for_reviews` must build a working client without requiring
/// any dummy repo slugs; the previous workaround of passing
/// `("_dummy","_dummy")` was fragile and confusing.
/// What: call `new_for_reviews` and confirm the client builds successfully
/// and does not populate owner/repo/repos with dummy values.
/// Test: owner and repo are empty; repos vec is empty; no panic or error.
#[test]
fn new_for_reviews_builds_without_dummy_slugs() {
    let cfg = gh(None, None);
    let client = GitHubClient::new_for_reviews(&cfg).expect("client builds");
    assert!(
        client.owner.is_empty(),
        "owner should be empty for reviews-only client"
    );
    assert!(
        client.repo.is_empty(),
        "repo should be empty for reviews-only client"
    );
    assert!(
        client.repos.is_empty(),
        "repos should be empty for reviews-only client"
    );
}

/// Why: the multi-repo constructor must accept a populated list and
/// expose every entry on `repos`. The first entry doubles as the
/// "primary" repo for issue endpoints.
/// What: build a client with two repos and inspect the internal state.
/// Test: `repos.len() == 2`, primary owner/repo matches index 0.
#[test]
fn new_for_prs_stores_all_repos() {
    let cfg = gh(None, Some("acme"));
    let client = GitHubClient::new_for_prs(
        &cfg,
        vec![
            ("acme".into(), "alpha".into()),
            ("acme".into(), "beta".into()),
        ],
    )
    .expect("client builds");
    assert_eq!(client.repos.len(), 2);
    assert_eq!(client.owner, "acme");
    assert_eq!(client.repo, "alpha");
}

/// Why: the slug parser is a small but critical helper — bad slugs must
/// be rejected with a clear message rather than silently producing
/// `("", "repo")` or similar nonsense.
/// What: a handful of well- and ill-formed slugs.
/// Test: positives parse, negatives return `Config` errors.
#[test]
fn parse_slug_validates_input() {
    assert_eq!(
        parse_slug("owner/repo").unwrap(),
        ("owner".to_string(), "repo".to_string())
    );
    assert!(parse_slug("no-slash").is_err());
    assert!(parse_slug("/repo").is_err());
    assert!(parse_slug("owner/").is_err());
}

/// Why: GitHub remotes come in several URL flavors — the URL parser
/// must cover the common HTTPS and SSH forms and reject non-GitHub hosts.
/// What: probe each supported form and a couple of negative cases.
/// Test: each call returns the expected `(owner, repo)` or `None`.
#[test]
fn extract_owner_repo_from_url_handles_common_forms() {
    assert_eq!(
        extract_owner_repo_from_url("https://github.com/acme/widget.git"),
        Some(("acme".to_string(), "widget".to_string()))
    );
    assert_eq!(
        extract_owner_repo_from_url("https://github.com/acme/widget"),
        Some(("acme".to_string(), "widget".to_string()))
    );
    assert_eq!(
        extract_owner_repo_from_url("git@github.com:acme/widget.git"),
        Some(("acme".to_string(), "widget".to_string()))
    );
    assert_eq!(
        extract_owner_repo_from_url("ssh://git@github.com/acme/widget.git"),
        Some(("acme".to_string(), "widget".to_string()))
    );
    assert_eq!(
        extract_owner_repo_from_url("https://user@github.com/acme/widget"),
        Some(("acme".to_string(), "widget".to_string()))
    );
    // Non-GitHub hosts: unsupported.
    assert!(extract_owner_repo_from_url("https://gitlab.com/acme/widget").is_none());
    assert!(extract_owner_repo_from_url("nonsense").is_none());
}

/// Confirm `commit_shas_for_pull` gates the merge SHA on `merged_at`.
///
/// Why: issue #101 — GitHub populates `merge_commit_sha` even for open
/// or closed-without-merge PRs (a `refs/pull/N/merge` test merge that
/// exists on no branch), which would write a non-joinable value into
/// `pull_requests.commit_shas`. Only merged PRs carry a joinable SHA.
/// What: maps `ApiPull` payloads through `commit_shas_for_pull`.
/// Test: non-merged PR with a populated SHA yields `"[]"`; a merged PR
/// with a SHA yields `r#"["some-sha"]"#`.
#[test]
fn commit_shas_gated_on_merged_at() {
    // Non-merged PR with a populated (test-merge) SHA -> empty array.
    let json = r#"{
        "number": 101,
        "title": "Open PR",
        "user": {"login": "octocat"},
        "state": "open",
        "created_at": "2024-01-15T10:30:00Z",
        "merged_at": null,
        "merge_commit_sha": "some-sha"
    }"#;
    let p: ApiPull = serde_json::from_str(json).expect("parses");
    assert!(p.merge_commit_sha.is_some());
    assert!(p.merged_at.is_none());
    assert_eq!(
        commit_shas_for_pull(&p).expect("encodes"),
        "[]",
        "non-merged PR with a populated SHA must not emit commit_shas",
    );

    // Closed-without-merge PR with a populated SHA -> empty array.
    let json = r#"{
        "number": 102,
        "title": "Closed-no-merge PR",
        "user": {"login": "octocat"},
        "state": "closed",
        "created_at": "2024-01-15T10:30:00Z",
        "merged_at": null,
        "merge_commit_sha": "some-sha"
    }"#;
    let p: ApiPull = serde_json::from_str(json).expect("parses");
    assert_eq!(
        commit_shas_for_pull(&p).expect("encodes"),
        "[]",
        "closed-without-merge PR must not emit commit_shas",
    );

    // Merged PR with a populated SHA -> joinable single-element array.
    let json = r#"{
        "number": 103,
        "title": "Merged PR",
        "user": {"login": "octocat"},
        "state": "closed",
        "created_at": "2024-01-15T10:30:00Z",
        "merged_at": "2024-01-16T12:00:00Z",
        "merge_commit_sha": "some-sha"
    }"#;
    let p: ApiPull = serde_json::from_str(json).expect("parses");
    assert!(p.merged_at.is_some());
    assert_eq!(
        commit_shas_for_pull(&p).expect("encodes"),
        r#"["some-sha"]"#,
        "merged PR with a SHA should emit a joinable commit_shas array",
    );

    // Merged PR with no SHA at all -> still empty array.
    let json = r#"{
        "number": 104,
        "title": "Merged PR missing SHA",
        "user": {"login": "octocat"},
        "state": "closed",
        "created_at": "2024-01-15T10:30:00Z",
        "merged_at": "2024-01-16T12:00:00Z",
        "merge_commit_sha": null
    }"#;
    let p: ApiPull = serde_json::from_str(json).expect("parses");
    assert_eq!(
        commit_shas_for_pull(&p).expect("encodes"),
        "[]",
        "merged PR without a SHA yields the empty array",
    );
}

/// Why: regression guard for issue #821. A background job re-ingesting an
/// OLDER snapshot must not be able to downgrade a PR already recorded as
/// `merged` back to `open` — the `fetched_at` guard on `store_pull_requests`
/// must reject a conflicting write whose `fetched_at` is not strictly newer.
/// What: upsert a `merged` PR with `fetched_at = "2026-01-02T00:00:00Z"`,
/// then upsert the same `(provider, repository, pr_number)` with `state =
/// "open"` and an OLDER `fetched_at = "2026-01-01T00:00:00Z"`. Asserts the
/// row still reads `state = "merged"` afterwards.
/// Test: this test.
#[test]
fn store_pull_requests_stale_write_guard_rejects_older_fetched_at() {
    let db = Database::open_in_memory().expect("open db");
    let client = GitHubClient::new(&gh(Some("acme/widget"), None)).expect("client");

    let fresh = sample_pr("acme/widget", 42, PrState::Merged, "2026-01-02T00:00:00Z");
    client
        .store_pull_requests(&db, &[fresh])
        .expect("initial upsert");

    let stale = sample_pr("acme/widget", 42, PrState::Open, "2026-01-01T00:00:00Z");
    client
        .store_pull_requests(&db, &[stale])
        .expect("stale upsert must not error, just be rejected by the WHERE guard");

    let state: String = db
        .connection()
        .query_row(
            "SELECT state FROM pull_requests \
             WHERE provider = 'github' AND repository = ?1 AND pr_number = 42",
            params!["acme/widget"],
            |r| r.get(0),
        )
        .expect("read back state");
    assert_eq!(
        state, "merged",
        "stale write with an older fetched_at must be rejected"
    );
}

/// Why: the flip side of the guard — issue #821 requires both branches of
/// the `WHERE excluded.fetched_at > pull_requests.fetched_at` predicate to
/// be exercised, not just the rejection path.
/// What: upsert a `merged` PR, then upsert the same triple with `state =
/// "open"` and a genuinely NEWER `fetched_at`. Asserts the update DOES
/// apply this time.
/// Test: this test.
#[test]
fn store_pull_requests_applies_genuinely_newer_fetched_at() {
    let db = Database::open_in_memory().expect("open db");
    let client = GitHubClient::new(&gh(Some("acme/widget"), None)).expect("client");

    let first = sample_pr("acme/widget", 77, PrState::Merged, "2026-01-01T00:00:00Z");
    client
        .store_pull_requests(&db, &[first])
        .expect("initial upsert");

    let newer = sample_pr("acme/widget", 77, PrState::Open, "2026-01-02T00:00:00Z");
    client
        .store_pull_requests(&db, &[newer])
        .expect("newer upsert");

    let state: String = db
        .connection()
        .query_row(
            "SELECT state FROM pull_requests \
             WHERE provider = 'github' AND repository = ?1 AND pr_number = 77",
            params!["acme/widget"],
            |r| r.get(0),
        )
        .expect("read back state");
    assert_eq!(
        state, "open",
        "a genuinely newer fetched_at must overwrite the previous row"
    );
}

// ─── fetch_issue: repo-visibility probe (#5980 CRITICAL 1 / MEDIUM 2) ─────────

mod fetch_issue_tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    /// A client pointed at `base`, with no token — the exact shape
    /// `trusty-audit`'s `resolve_github_access` produces when `gh auth token`
    /// fails (#5980).
    fn client_at(base: &str) -> GitHubClient {
        GitHubClient::new(&gh(Some("acme/private-repo"), None))
            .expect("client builds")
            .with_api_base(base)
    }

    /// Against `4e951393b` (this PR's original head) this passes when it
    /// should fail: `fetch_issue` mapped every 404 to `Ok(None)`, so a
    /// private repository the credential can't see — which 404s on EVERY
    /// request, issue endpoint included — read exactly like "issue #42
    /// doesn't exist". The visibility probe distinguishes them: the repo
    /// endpoint 404s too, so this must now be `Err`, not `Ok(None)`.
    #[tokio::test]
    async fn a_private_repo_with_no_visible_credential_errors_instead_of_returning_none() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/private-repo/issues/42"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/private-repo"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let err = client_at(&server.uri())
            .fetch_issue(42)
            .await
            .expect_err("an invisible repo must error, not report 'no such issue'");
        assert!(
            matches!(err, CollectError::GithubApi { status: 404, .. }),
            "{err:?}"
        );
    }

    /// The other side of the same 404: the repo IS visible, so a 404 on the
    /// issue endpoint alone means the issue genuinely does not exist.
    #[tokio::test]
    async fn a_genuinely_missing_issue_on_a_visible_repo_returns_none() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/private-repo/issues/42"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/private-repo"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 1,
                "full_name": "acme/private-repo"
            })))
            .mount(&server)
            .await;

        let issue = client_at(&server.uri())
            .fetch_issue(42)
            .await
            .expect("a visible repo's genuinely-missing issue must not error");
        assert!(issue.is_none(), "{issue:?}");
    }

    /// The probe is cached per client instance: two issue lookups that both
    /// 404 must not repeat the repo-visibility request a second time.
    #[tokio::test]
    async fn the_repo_visibility_probe_runs_at_most_once_per_client() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/private-repo/issues/42"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/private-repo/issues/43"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/private-repo"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 1,
                "full_name": "acme/private-repo"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = client_at(&server.uri());
        assert!(client
            .fetch_issue(42)
            .await
            .expect("first lookup")
            .is_none());
        assert!(client
            .fetch_issue(43)
            .await
            .expect("second lookup")
            .is_none());
        // `.expect(1)` on the repo-visibility mock is verified when `server`
        // drops at the end of this test — a second probe call panics there.
    }
}

// ─── Bounded pagination and rate-limit termination (#6084) ────────────────────

mod bounded_fetch_tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::collect::github::budget::{MAX_PAGES, PULLS_MAX_PAGES};
    use crate::collect::github::client::PAGE_SIZE;
    use crate::collect::pr_provider::PrProvider;

    fn client_at(base: &str) -> GitHubClient {
        GitHubClient::new(&gh(Some("acme/widgets"), None))
            .expect("client builds")
            .with_api_base(base)
    }

    /// One full page of issues — the answer that keeps a pre-fix walk going.
    fn full_page() -> serde_json::Value {
        let items: Vec<serde_json::Value> = (0..PAGE_SIZE)
            .map(|i| {
                serde_json::json!({
                    "number": i + 1,
                    "title": "t",
                    "state": "open",
                    "html_url": "https://example.invalid/1",
                })
            })
            .collect();
        serde_json::Value::Array(items)
    }

    /// One full page of pull requests for the `/pulls` walk (a PR payload).
    fn full_pulls_page() -> serde_json::Value {
        let items: Vec<serde_json::Value> = (0..PAGE_SIZE)
            .map(|i| {
                serde_json::json!({
                    "number": i + 1,
                    "title": "t",
                    "state": "open",
                    "created_at": "2026-01-01T00:00:00Z",
                })
            })
            .collect();
        serde_json::Value::Array(items)
    }

    /// `rows` pull requests for `/pulls` page `page`, numbered
    /// `(page-1)*PAGE_SIZE + i` for `i` in `1..=rows`, so every row in a walk
    /// carries a distinct PR number and a duplicated or skipped page shows up
    /// in the collected set.
    fn pulls_page(page: u32, rows: u32) -> serde_json::Value {
        let items: Vec<serde_json::Value> = (1..=rows)
            .map(|i| {
                serde_json::json!({
                    "number": (page - 1) * PAGE_SIZE + i,
                    "title": "t",
                    "state": "open",
                    "created_at": "2026-01-01T00:00:00Z",
                })
            })
            .collect();
        serde_json::Value::Array(items)
    }

    /// A `/pulls` listing whose pages `1..=full_pages` are full
    /// ([`pulls_page`]) and whose every later page answers `tail`.
    struct PagedPulls {
        full_pages: u32,
        tail: ResponseTemplate,
    }

    impl wiremock::Respond for PagedPulls {
        fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
            let page = req
                .url
                .query_pairs()
                .find(|(k, _)| k == "page")
                .and_then(|(_, v)| v.parse::<u32>().ok())
                .unwrap_or(1);
            if page <= self.full_pages {
                ResponseTemplate::new(200).set_body_json(pulls_page(page, PAGE_SIZE))
            } else {
                self.tail.clone()
            }
        }
    }

    /// Why (#200): the raised pulls cap lets a walk run for 150+ pages, so a
    /// rate limit that lands mid-walk is now the likely way a large listing
    /// ends early. Before this fix that arm only logged a warning, so the run
    /// stored a short listing that read exactly like a complete one.
    /// What: pages 1–150 are full; page 151 answers 429 with a `Retry-After`
    /// longer than a 1 s run budget, so the walk stops there. The 15,000 rows
    /// fetched are kept and exactly one PARTIAL notice names the shortfall.
    #[tokio::test]
    async fn a_pulls_listing_rate_limited_mid_walk_keeps_its_rows_and_says_partial() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widgets/pulls"))
            .respond_with(PagedPulls {
                full_pages: 150,
                tail: ResponseTemplate::new(429).insert_header("retry-after", "30"),
            })
            .mount(&server)
            .await;

        let client = client_at(&server.uri()).with_run_budget(
            &crate::collect::github::budget::RunBudget::with_sleep_budget(
                std::time::Duration::from_secs(1),
            ),
        );
        let prs = client.fetch_pull_requests().await.expect("walk returns");

        assert_eq!(prs.len(), 15_000, "pages 1-150 must be kept");
        let notices = client.fetch_notices();
        // #246: the repository's notice, then its org's count line.
        assert_eq!(
            notices.len(),
            2,
            "a rate-limited pulls walk must be reported, got: {notices:?}"
        );
        assert!(notices[0].contains("PARTIAL"), "got: {}", notices[0]);
        assert!(notices[0].contains("acme/widgets"), "got: {}", notices[0]);
        assert!(
            notices[1].contains("org acme: 1 of 1 repositories truncated"),
            "got: {}",
            notices[1]
        );
    }

    /// Why (#200): the rate-limit breaker stays tripped once it trips, so every
    /// repository after a throttled one fails on page 1. A page-1 throttle
    /// recorded nothing, and those repositories read as having no PRs.
    /// What: repo A trips the breaker at page 3; repo B is then throttled on
    /// page 1. Both get a PARTIAL notice, and repo A's rows are kept.
    #[tokio::test]
    async fn a_page_1_throttle_after_the_breaker_trips_is_reported_partial() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widgets/pulls"))
            .respond_with(PagedPulls {
                full_pages: 2,
                tail: ResponseTemplate::new(429).insert_header("retry-after", "30"),
            })
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/gadgets/pulls"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "30"))
            .mount(&server)
            .await;

        let mut client = client_at(&server.uri()).with_run_budget(
            &crate::collect::github::budget::RunBudget::with_sleep_budget(
                std::time::Duration::from_secs(1),
            ),
        );
        client.repos = vec![
            ("acme".to_string(), "widgets".to_string()),
            ("acme".to_string(), "gadgets".to_string()),
        ];
        let prs = client.fetch_pull_requests().await.expect("walk returns");

        assert_eq!(
            prs.len(),
            2 * PAGE_SIZE as usize,
            "repo A's rows must be kept"
        );
        let notices = client.fetch_notices();
        // #246: both repositories share org `acme`'s breaker, so both are
        // cut; the third notice is the org's count line.
        assert_eq!(
            notices.len(),
            3,
            "both throttled repos must be reported, got: {notices:?}"
        );
        assert!(
            notices[2].contains("org acme: 2 of 2 repositories truncated"),
            "got: {notices:?}"
        );
        assert!(
            notices.iter().all(|n| n.contains("PARTIAL")),
            "got: {notices:?}"
        );
        assert!(
            notices.iter().any(|n| n.contains("acme/widgets")),
            "got: {notices:?}"
        );
        assert!(
            notices.iter().any(|n| n.contains("acme/gadgets")),
            "got: {notices:?}"
        );
    }

    /// Why (#246): the PR listing walked every org on one run breaker, so a
    /// rate limit in the first org stopped every repository of a later org at
    /// page 1 and the later org was systematically under-collected.
    /// What: org `acme` is rate-limited on page 3 with a `Retry-After` longer
    /// than its share of a 1 s run budget, so its breaker latches. Org
    /// `globex` is listed after it: two full pages and a short third page.
    /// Asserts `globex` is listed in full (205 rows), the run breaker is still
    /// open, and the notices name `acme` alone, with its count line.
    /// Test: itself. Pre-fix the `acme` trip latched the run breaker, so
    /// `globex` page 1 was refused without a request: `globex` got 0 rows
    /// instead of 205, and a PARTIAL notice for `globex/tools`.
    #[tokio::test]
    async fn a_second_org_is_fully_listed_after_the_first_trips_its_budget() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widgets/pulls"))
            .respond_with(PagedPulls {
                full_pages: 2,
                tail: ResponseTemplate::new(429).insert_header("retry-after", "30"),
            })
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/globex/tools/pulls"))
            .respond_with(PagedPulls {
                full_pages: 2,
                tail: ResponseTemplate::new(200).set_body_json(pulls_page(3, 5)),
            })
            .mount(&server)
            .await;

        let run = crate::collect::github::budget::RunBudget::with_sleep_budget(
            std::time::Duration::from_secs(1),
        );
        let mut client = client_at(&server.uri()).with_run_budget(&run);
        client.repos = vec![
            ("acme".to_string(), "widgets".to_string()),
            ("globex".to_string(), "tools".to_string()),
        ];
        let prs = client.fetch_pull_requests().await.expect("walk returns");

        let globex = prs
            .iter()
            .filter(|p| p.repository == "globex/tools")
            .count();
        assert_eq!(
            globex,
            2 * PAGE_SIZE as usize + 5,
            "the second org must be listed in full"
        );
        assert_eq!(
            prs.len(),
            4 * PAGE_SIZE as usize + 5,
            "acme's two pages are kept"
        );
        assert!(
            run.shared().tripped_error().is_none(),
            "one org's trip must not latch the run breaker"
        );
        let notices = client.fetch_notices();
        assert!(
            notices.iter().all(|n| !n.contains("globex")),
            "globex was not truncated, got: {notices:?}"
        );
        assert!(
            notices
                .iter()
                .any(|n| n.contains("org acme: 1 of 1 repositories truncated")),
            "got: {notices:?}"
        );
    }

    /// Why: every listing here looped until the server returned a short page,
    /// which trusts the server to end the walk. A server that always answers
    /// with a full page never does — this test does not terminate against the
    /// pre-fix code.
    /// What: asserts the walk stops at exactly [`MAX_PAGES`] requests and that
    /// the shortened result is reported rather than presented as complete.
    #[tokio::test]
    async fn a_listing_that_never_ends_stops_at_the_page_cap_and_says_so() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widgets/issues"))
            .respond_with(ResponseTemplate::new(200).set_body_json(full_page()))
            .mount(&server)
            .await;

        let client = client_at(&server.uri());
        let issues = client.list_issues("all", None).await.expect("walk returns");

        assert_eq!(issues.len(), (MAX_PAGES * PAGE_SIZE) as usize);
        let requests = server
            .received_requests()
            .await
            .map(|r| r.len())
            .unwrap_or_default();
        assert_eq!(requests, MAX_PAGES as usize, "the walk must be finite");

        let notices = client.fetch_notices();
        assert_eq!(notices.len(), 1, "a trimmed walk must be reported");
        assert!(
            notices[0].contains("PARTIAL"),
            "the notice must say the result is incomplete, got: {}",
            notices[0]
        );
    }

    /// Why (#200): the bulk PR listing is the only walk that scales with a
    /// repository's entire PR history, and real repositories exceed the shared
    /// 10,000-PR bound. A listing whose first 100 pages are all full — i.e. a
    /// repository with more than 10,000 PRs — must keep walking past the shared
    /// cap and collect the remainder, not truncate at page 100.
    /// What: pages 1–100 are full and page 101 answers short (the real end of
    /// the list); every page carries distinct PR numbers. The walk must fetch
    /// all 101 pages and collect exactly PRs 1..=10,050, so a duplicated or
    /// skipped page at the 100→101 boundary fails it.
    /// Test: itself — the pre-fix walk stops at 100 requests and returns only
    /// 10,000 rows, so this assertion fails before the fix.
    #[tokio::test]
    async fn a_pulls_listing_pages_past_the_shared_cap_and_collects_fully() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widgets/pulls"))
            .respond_with(PagedPulls {
                full_pages: MAX_PAGES,
                tail: ResponseTemplate::new(200).set_body_json(pulls_page(MAX_PAGES + 1, 50)),
            })
            .mount(&server)
            .await;

        let client = client_at(&server.uri());
        let prs = client
            .fetch_pull_requests()
            .await
            .expect("the walk returns a complete list");

        // 100 full pages (10,000) + the 50-row final page, no truncation.
        assert_eq!(
            prs.len(),
            ((MAX_PAGES * PAGE_SIZE) + 50) as usize,
            "a repository past the shared cap must collect fully, not truncate"
        );
        // #200: every PR exactly once — no duplicate or gap across 100→101.
        let numbers: std::collections::BTreeSet<u64> = prs.iter().map(|p| p.pr_number).collect();
        let expected: std::collections::BTreeSet<u64> = (1..=10_050).collect();
        assert_eq!(
            numbers, expected,
            "the walk must collect exactly PRs 1..=10,050"
        );
        let requests = server
            .received_requests()
            .await
            .map(|r| r.len())
            .unwrap_or_default();
        assert_eq!(
            requests,
            (MAX_PAGES + 1) as usize,
            "the walk must reach page 101, not stop at the shared cap"
        );
        assert!(
            client.fetch_notices().is_empty(),
            "a complete walk must not be reported as PARTIAL, got: {:?}",
            client.fetch_notices()
        );
    }

    /// Why (#200): the raised bound must stay finite — #6084's guarantee that a
    /// never-ending `/pulls` listing cannot loop forever. The pulls cap is
    /// [`PULLS_MAX_PAGES`] (200k PRs), not the shared 10,000.
    /// What: a listing that always answers full must stop at exactly
    /// [`PULLS_MAX_PAGES`] requests and be reported PARTIAL.
    #[tokio::test]
    async fn a_pulls_listing_that_never_ends_stops_at_the_pulls_cap_and_says_so() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widgets/pulls"))
            .respond_with(ResponseTemplate::new(200).set_body_json(full_pulls_page()))
            .mount(&server)
            .await;

        let client = client_at(&server.uri());
        let prs = client.fetch_pull_requests().await.expect("walk returns");

        assert_eq!(
            prs.len(),
            (PULLS_MAX_PAGES * PAGE_SIZE) as usize,
            "the pulls walk must be bounded by the pulls cap"
        );
        let requests = server
            .received_requests()
            .await
            .map(|r| r.len())
            .unwrap_or_default();
        assert_eq!(
            requests, PULLS_MAX_PAGES as usize,
            "the pulls walk must be finite at the pulls cap"
        );
        let notices = client.fetch_notices();
        assert_eq!(notices.len(), 1, "a trimmed pulls walk must be reported");
        assert!(notices[0].contains("PARTIAL"), "got: {}", notices[0]);
    }

    /// Why: the notice has to reach the pipeline through the trait the
    /// collector actually drives, not only through the concrete client.
    #[tokio::test]
    async fn truncation_notices_reach_the_provider_trait() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widgets/issues"))
            .respond_with(ResponseTemplate::new(200).set_body_json(full_page()))
            .mount(&server)
            .await;

        let client = client_at(&server.uri());
        assert!(PrProvider::fetch_notices(&client).is_empty());
        let _ = client.list_issues("all", None).await.expect("walk returns");
        assert_eq!(PrProvider::fetch_notices(&client).len(), 1);
    }

    /// Why: on the live repro each of 2625 pull requests paid four rejected
    /// requests, because a rate limit that outlived one call had no way to stop
    /// the next. Once this client's budget latches, every remaining call must
    /// terminate without sending anything.
    #[tokio::test]
    async fn a_rate_limit_terminates_the_client_instead_of_repeating_per_item() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
            .mount(&server)
            .await;

        let client = client_at(&server.uri());
        let first = client
            .fetch_pr_reviews_for_repo("acme", "widgets", 1)
            .await
            .expect_err("a permanent rate limit must not read as `no reviews`");
        assert!(matches!(first, CollectError::Throttled { status: 429, .. }));

        let before = server
            .received_requests()
            .await
            .map(|r| r.len())
            .unwrap_or_default();
        for pr in 2..=50u64 {
            let e = client
                .fetch_pr_reviews_for_repo("acme", "widgets", pr)
                .await
                .expect_err("every later PR must fail fast");
            assert!(matches!(e, CollectError::Throttled { .. }));
        }
        let after = server
            .received_requests()
            .await
            .map(|r| r.len())
            .unwrap_or_default();
        assert_eq!(
            before, after,
            "49 further PRs must cost zero requests once the breaker has latched"
        );
    }
}

/// Why (#6565): #6084's budget bounds a CLIENT, and one `tga collect` builds
/// several — org discovery, the PR sweep, the reviewer pass. Each owning its own
/// allowance meant the 120 s ceiling was charged once per client, so the
/// wall-clock a run could spend asleep scaled with the number of clients rather
/// than being the fixed bound the constant reads as. This is the assertion that
/// the allowance is now per-RUN.
/// What: two clients built from one [`RunBudget`]; the first spends 2 s of a 3 s
/// allowance and the second is refused a 2 s wait it would have been granted
/// from a fresh budget. The breaker the refusal latches is then already latched
/// for the first client too.
/// Test: itself.
#[test]
fn two_clients_draw_down_one_run_budget() {
    use std::time::Duration;

    use crate::collect::github::budget::RunBudget;

    let cfg = gh(Some("acme/widget"), None);
    let run = RunBudget::with_sleep_budget(Duration::from_secs(3));
    let first = GitHubClient::new_for_reviews(&cfg)
        .expect("client builds")
        .with_run_budget(&run);
    let second = GitHubClient::new_for_reviews(&cfg)
        .expect("client builds")
        .with_run_budget(&run);

    first
        .budget
        .shared()
        .reserve(Duration::from_secs(2), 429)
        .expect("2s fits in a 3s run allowance");

    let refused = second.budget.shared().reserve(Duration::from_secs(2), 429);
    assert!(
        refused.is_err(),
        "the second client must draw down the SAME allowance — 1s remains, not a fresh 3s"
    );
    assert!(
        first.budget.shared().tripped_error().is_some(),
        "a breaker latched by one client must already be latched for the other"
    );
}

/// Why: the sharing must come from the handle a run passes down, not from
/// clients being globally coupled — two independent runs (or a standalone
/// caller like `tga profile`) must not exhaust each other's allowance.
/// What: clients built from two different `RunBudget`s each get their own 3 s.
/// Test: itself.
#[test]
fn separate_run_budgets_do_not_share_an_allowance() {
    use std::time::Duration;

    use crate::collect::github::budget::RunBudget;

    let cfg = gh(Some("acme/widget"), None);
    let first = GitHubClient::new_for_reviews(&cfg)
        .expect("client builds")
        .with_run_budget(&RunBudget::with_sleep_budget(Duration::from_secs(3)));
    let second = GitHubClient::new_for_reviews(&cfg)
        .expect("client builds")
        .with_run_budget(&RunBudget::with_sleep_budget(Duration::from_secs(3)));

    first
        .budget
        .shared()
        .reserve(Duration::from_secs(3), 429)
        .expect("3s fits");
    second
        .budget
        .shared()
        .reserve(Duration::from_secs(3), 429)
        .expect("a separate run keeps its own allowance");
}

/// Why (#6565): a truncation one client records is a fact about the RUN, so the
/// ledger has to be shared too — a caller reading notices off a different client
/// than the one that hit the cap would report the results as complete.
/// What: a page cap tripped on one client is visible in the other's
/// `fetch_notices`.
/// Test: itself.
#[test]
fn a_truncation_recorded_by_one_client_is_visible_to_the_other() {
    use crate::collect::github::budget::RunBudget;

    let cfg = gh(Some("acme/widget"), None);
    let run = RunBudget::new();
    let first = GitHubClient::new_for_reviews(&cfg)
        .expect("client builds")
        .with_run_budget(&run);
    let second = GitHubClient::new_for_reviews(&cfg)
        .expect("client builds")
        .with_run_budget(&run);

    assert!(second.fetch_notices().is_empty());
    assert!(first.page_cap_reached(
        "pulls",
        "acme/widget",
        crate::collect::github::budget::PULLS_MAX_PAGES + 1
    ));
    assert_eq!(
        second.fetch_notices().len(),
        1,
        "the run's truncation ledger is shared, so either client reports it"
    );
}
