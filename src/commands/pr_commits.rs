//! `tga pr-commits` (#329): store each merged PR's full commit list from
//! local git refs.
//!
//! Why: cto-reports#1530 (option B) needs the commits behind squash- and
//! rebase-merged PRs without one GitHub API call per PR.
//! What: maps each configured repository to its clone and its GitHub slug,
//! then calls [`tga::collect::pr_commit_list::run`]. Not part of `collect` or
//! `analyze`; a weekly job runs it on its own, scoped with `--repo`.
//! Test: `tests` below; the computation is tested in
//! `collect::pr_commit_list_tests`.

use std::time::Duration;

use clap::Args;

use tga::collect::github::repo_resolver::resolve_repo_slug;
use tga::collect::pm_adapter::scope::repo_label;
use tga::collect::pr_commit_list::{
    count_unresolved_merged, mark_no_clone, run as run_lists, RepoTarget, RunOptions, RunSummary,
    DEFAULT_PR_FETCH_TIMEOUT, PR_COMMIT_LIST_CAP,
};
use tga::core::config::{expand_path, Config};
use tga::core::db::Database;

/// Arguments for `tga pr-commits`. The config and database come from the
/// global `--config` / `--database` flags.
#[derive(Args, Debug, Default, Clone, PartialEq, Eq)]
#[command(
    about = "Store each merged GitHub PR's full commit list from local git refs (no GitHub API).",
    long_about = "For every GitHub pull request stored for a configured repository, compute\n\
`git rev-list H --not M^1` from the local clone and write pull_requests.pr_commit_shas,\n\
pr_commit_list_status and pr_commit_list_total. M is the stored merge SHA; H is\n\
refs/pull/N/head, else M^2 for a merge commit.\n\n\
First fetches +refs/pull/*/head:refs/pull/*/head from origin (a git fetch, not a\n\
GitHub API call). Pull heads never land in refs/remotes/origin/*, so `tga collect`\n\
does not walk them. --no-fetch uses the refs already in the clone.\n\n\
Each repository's fetch is bounded by --fetch-timeout (default 120 s). A fetch\n\
that times out or fails is logged and the repository uses its local refs.\n\n\
A failed repository or PR is logged and keeps its stored values; the command\n\
then exits 1 after the summary.",
    after_help = "EXAMPLES:\n\
  tga pr-commits\n\
  tga pr-commits --repo acme/api --repo widgets\n\
  tga pr-commits --no-fetch\n\
  tga pr-commits --fetch-timeout 300"
)]
pub struct PrCommitsArgs {
    /// Only these repositories: a config name (or path basename) or a GitHub
    /// `owner/name`. Repeatable or comma-separated. Default: every configured
    /// repository.
    #[arg(long = "repo", value_name = "REPO", value_delimiter = ',')]
    pub repos: Vec<String>,

    /// Skip the pull-head fetch; use the refs already in each clone.
    #[arg(long, default_value_t = false)]
    pub no_fetch: bool,

    /// Wall-clock limit in seconds on each repository's pull-head fetch.
    /// A fetch that runs longer is abandoned and the repository uses its
    /// local refs. Default: 120.
    // #335: `Option` so a derived `Default` still means the documented 120 s.
    #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u64).range(1..))]
    pub fetch_timeout: Option<u64>,
}

/// Run `tga pr-commits` and print the summary line.
///
/// Why: #329 — a separate, scoped, non-fatal pass for the weekly job.
/// What: resolves every configured repository's GitHub slug (`github.repo`
/// when it is set and exactly one repository is configured, else
/// `github_repo`, `origin`, or org + name as the PR fetcher does), keeps the
/// `--repo` subset, and runs the pass with each repository's
/// `fetch_timeout_secs` as its socket timeout and `--fetch-timeout` (default
/// 120 s) as its wall-clock fetch limit (#335). A selected repository with no resolvable slug is
/// logged and counted as failed. Two configured repositories with the same
/// slug run once. Without `--repo`,
/// merged PRs with no configured GitHub clone get `no_clone`, then those
/// still holding a NULL status are counted, logged and printed as
/// `unresolved_merged=N`. Prints
/// one summary line to stdout.
/// Test: `tests::select_scopes_by_name_and_slug`,
/// `tests::an_unknown_repo_filter_is_an_error`,
/// `tests::dedup_by_slug_keeps_the_first_target`,
/// `tests::any_failure_is_an_error_after_the_summary`.
///
/// # Errors
///
/// A `--repo` value that matches no configured repository; a malformed
/// `github_repo` in the config; and, after every repository has run and the
/// summary is printed, any failed repository or PR (#329: exit 1).
pub fn run(config: Config, db: &Database, args: PrCommitsArgs) -> anyhow::Result<()> {
    let (targets, unresolved) = resolve_targets(&config)?;
    let targets = dedup_by_slug(targets);
    // #329: every configured clone's slug, before `--repo` narrows the list.
    let covered: Vec<String> = targets.iter().map(|t| t.slug.clone()).collect();
    let (targets, unresolved) = select(targets, unresolved, &args.repos)?;
    let opts = RunOptions {
        fetch: !args.no_fetch,
        cap: PR_COMMIT_LIST_CAP,
        // #335: per-repository wall-clock bound on the pull-head fetch.
        fetch_deadline: args
            .fetch_timeout
            .map_or(DEFAULT_PR_FETCH_TIMEOUT, Duration::from_secs),
        ..RunOptions::default()
    };
    let mut summary = run_lists(db.connection(), &targets, &opts);
    for name in unresolved {
        tracing::warn!(repo = %name, "pr-commits: no GitHub owner/name resolves; repository skipped");
        summary
            .failed_repos
            .push((name, "no GitHub owner/name resolves".to_string()));
    }
    // #329: a merged PR no configured clone covers gets `no_clone`; the
    // residual NULL count is the check that nothing was missed.
    if args.repos.is_empty() {
        mark_no_clone(db.connection(), &covered, &mut summary)?;
        let n = count_unresolved_merged(db.connection())?;
        if n > 0 {
            tracing::warn!(
                unresolved_merged = n,
                "pr-commits: merged PRs with no commit-list status after the run"
            );
        }
        summary.unresolved_merged = Some(n);
    }
    println!("{}", summary.render());
    outcome(&summary)
}

/// `Err` when any repository or PR failed, so a scheduled job sees it (#329).
fn outcome(summary: &RunSummary) -> anyhow::Result<()> {
    anyhow::ensure!(
        !summary.has_failures(),
        "pr-commits: {} repo(s) and {} PR(s) failed; their stored values were kept",
        summary.failed_repos.len(),
        summary.failed_prs
    );
    Ok(())
}

/// Drop a target whose slug (ignoring case) an earlier target already has.
///
/// #329: matches the PR fetcher's case-insensitive dedup (#266), so one
/// repository is not fetched and written twice.
fn dedup_by_slug(targets: Vec<RepoTarget>) -> Vec<RepoTarget> {
    let mut seen = std::collections::HashSet::new();
    targets
        .into_iter()
        .filter(|t| {
            let fresh = seen.insert(t.slug.to_lowercase());
            if !fresh {
                tracing::warn!(
                    repo = %t.name,
                    slug = %t.slug,
                    "pr-commits: repository resolves to an already-listed GitHub repo; skipped"
                );
            }
            fresh
        })
        .collect()
}

/// Every configured repository with a resolvable slug, plus the labels of
/// those without one.
fn resolve_targets(config: &Config) -> anyhow::Result<(Vec<RepoTarget>, Vec<String>)> {
    let github = config.github.as_ref();
    let single = github
        .and_then(|g| g.repo.clone())
        .filter(|_| config.repositories.len() == 1);
    let default_org = github.and_then(|g| g.org.as_deref());
    let mut out = Vec::new();
    let mut unresolved = Vec::new();
    for cfg in &config.repositories {
        let name = repo_label(cfg);
        let slug = match &single {
            // #329: single-repo mode stores PR rows under `github.repo`.
            Some(s) => Some(s.clone()),
            None => resolve_repo_slug(cfg, default_org)?.map(|(o, r)| format!("{o}/{r}")),
        };
        match slug {
            Some(slug) => out.push(RepoTarget {
                name,
                path: expand_path(&cfg.path),
                slug,
                // #329: the same per-repo socket bound `tga collect` applies;
                // #335: clamped to the wall-clock --fetch-timeout.
                fetch_timeout: cfg.fetch_timeout_secs.map(Duration::from_secs),
            }),
            None => unresolved.push(name),
        }
    }
    Ok((out, unresolved))
}

/// Keep the targets and unresolved labels `filters` name; all when empty.
///
/// A filter matches a label or an `owner/name`, ignoring case. A filter that
/// matches nothing is an error, so a typo never runs zero repositories.
fn select(
    targets: Vec<RepoTarget>,
    unresolved: Vec<String>,
    filters: &[String],
) -> anyhow::Result<(Vec<RepoTarget>, Vec<String>)> {
    if filters.is_empty() {
        return Ok((targets, unresolved));
    }
    let hits_target = |t: &RepoTarget| {
        filters
            .iter()
            .any(|f| t.name.eq_ignore_ascii_case(f) || t.slug.eq_ignore_ascii_case(f))
    };
    let hits_label = |l: &String| filters.iter().any(|f| l.eq_ignore_ascii_case(f));
    let unknown: Vec<&String> = filters
        .iter()
        .filter(|f| {
            !targets
                .iter()
                .any(|t| t.name.eq_ignore_ascii_case(f) || t.slug.eq_ignore_ascii_case(f))
                && !unresolved.iter().any(|l| l.eq_ignore_ascii_case(f))
        })
        .collect();
    anyhow::ensure!(
        unknown.is_empty(),
        "--repo {unknown:?} matches no configured repository (use a config name or owner/name)"
    );
    Ok((
        targets.into_iter().filter(|t| hits_target(t)).collect(),
        unresolved.into_iter().filter(|l| hits_label(l)).collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(name: &str, slug: &str) -> RepoTarget {
        RepoTarget {
            name: name.into(),
            path: format!("/tmp/{name}").into(),
            slug: slug.into(),
            fetch_timeout: None,
        }
    }

    fn names(v: &[RepoTarget]) -> Vec<&str> {
        v.iter().map(|t| t.name.as_str()).collect()
    }

    /// Why: #329 criterion 5 — the weekly job scopes to a repo subset.
    /// Test: this test.
    #[test]
    fn select_scopes_by_name_and_slug() {
        let all = || vec![target("api", "acme/api"), target("web", "acme/web-app")];
        let lost = || vec!["local-only".to_string()];
        let (t, u) = select(all(), lost(), &[]).expect("all");
        assert_eq!((names(&t), u.len()), (vec!["api", "web"], 1));
        let (t, u) = select(all(), lost(), &["ACME/web-app".into()]).expect("slug");
        assert_eq!((names(&t), u.len()), (vec!["web"], 0));
        let (t, u) = select(all(), lost(), &["api".into(), "local-only".into()]).expect("name");
        assert_eq!((names(&t), u.len()), (vec!["api"], 1));
    }

    /// Why: a mistyped `--repo` must not run zero repositories and exit 0.
    /// Test: this test.
    #[test]
    fn an_unknown_repo_filter_is_an_error() {
        let err =
            select(vec![target("api", "acme/api")], vec![], &["nope".into()]).expect_err("error");
        assert!(err.to_string().contains("nope"), "{err}");
    }

    /// Why: #329 review — two config entries for one GitHub repo run once.
    /// Test: this test.
    #[test]
    fn dedup_by_slug_keeps_the_first_target() {
        let got = dedup_by_slug(vec![
            target("api", "acme/api"),
            target("api-mirror", "ACME/API"),
            target("web", "acme/web"),
        ]);
        assert_eq!(names(&got), ["api", "web"]);
    }

    /// Why: #335 criterion 1 — `--fetch-timeout` overrides the 120 s default
    /// and rejects 0, which would abort every fetch.
    /// Test: this test.
    #[test]
    fn fetch_timeout_flag_overrides_the_default() {
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            args: PrCommitsArgs,
        }
        use clap::Parser;
        let parse = |argv: &[&str]| Cli::try_parse_from(argv).map(|c| c.args.fetch_timeout);
        assert_eq!(parse(&["tga"]).expect("default"), None);
        assert_eq!(
            parse(&["tga", "--fetch-timeout", "300"]).expect("flag"),
            Some(300)
        );
        assert!(parse(&["tga", "--fetch-timeout", "0"]).is_err());
        assert_eq!(DEFAULT_PR_FETCH_TIMEOUT, Duration::from_secs(120));
    }

    /// Why: #329 review — a failed repo or PR exits non-zero; a clean run is Ok.
    /// Test: this test.
    #[test]
    fn any_failure_is_an_error_after_the_summary() {
        assert!(outcome(&RunSummary::default()).is_ok());
        let pr = RunSummary {
            failed_prs: 1,
            ..RunSummary::default()
        };
        assert!(outcome(&pr).is_err());
        let repo = RunSummary {
            failed_repos: vec![("api".into(), "boom".into())],
            ..RunSummary::default()
        };
        assert!(outcome(&repo).is_err());
    }
}
