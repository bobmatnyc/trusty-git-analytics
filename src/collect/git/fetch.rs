//! Remote fetch helper used prior to revwalk.
//!
//! Performs a non-interactive `git fetch` against a configured remote so
//! the local clone has the latest commits before [`super::GitCollector`]
//! walks history.  Since tga 2.6.0 the fetch is **required** by default:
//! if the remote cannot be reached, `tga collect` errors rather than
//! silently walking stale local refs.  Pass `--allow-stale` to revert to
//! the old best-effort behaviour.
//!
//! ## Authentication strategy (tried in order)
//!
//! 1. SSH agent (if running and has a usable key)
//! 2. SSH key files at `~/.ssh/id_ed25519` then `~/.ssh/id_rsa`
//! 3. HTTPS token from `GITHUB_TOKEN` or `GH_TOKEN` environment variable
//!    (used as the password with username `x-access-token` — the standard
//!    GitHub Personal-Access-Token / GitHub App token form)
//! 4. Git credential helper (falls through to the platform keychain, e.g.
//!    `osxkeychain`, `store`, or `manager-core`)
//!
//! Each is offered at most once per fetch, in that order: libgit2 re-enters
//! the credential callback after every rejection, so a callback that answered
//! from the top each time would re-offer source 1 forever (#6782).
//!
//! **No interactive prompts** — SSH BatchMode-equivalent. We never ask
//! for a password or passphrase, because the binary is typically run
//! in CI / background tasks where stdin is unavailable.

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use git2::{Cred, CredentialType, FetchOptions, RemoteCallbacks, Repository};
use tracing::{info, warn};

use crate::collect::collector::{FetchOutcome, PerRepoFetch};
use crate::collect::errors::Result;
use crate::collect::git::retry::{fetch_with_retry, RetryBudget, RetryPolicy};

/// Fetch all refs from the configured remote before walking.
///
/// Why: backwards-compatible soft-fail wrapper; callers that do not need
/// per-repo outcome tracking use this.
/// What: returns `Ok(())` whether the fetch succeeds or fails so that
/// collection can always proceed on whatever the local clone has.
/// `timeout` bounds the connect and each socket read/write; `None` restores
/// libgit2's defaults. Either way it is applied under the timeout lock (#286).
/// Test: `extractor::tests::legacy_collect_window_fetch_times_out`.
pub fn fetch_remote(repo: &Repository, remote_name: &str, timeout: Option<Duration>) -> Result<()> {
    // #286: the legacy path skipped the lock and inherited a stale timeout.
    let _timeout_guard = apply_fetch_timeout(timeout)?;
    fetch_once(repo, remote_name).map(|_| ())
}

/// Fetch all refs from the configured remote and return a typed outcome.
///
/// Why: `fetch_remote` discards success/failure information; this variant
/// surfaces it as a [`FetchOutcome`] so the CLI can print an end-of-run
/// summary table (requirement #334).
/// What: attempts `git fetch <remote_name>`.  Returns:
///   - `FetchOutcome::Success` on a clean fetch,
///   - `FetchOutcome::Skipped` when the named remote does not exist
///     (local-only repos are a supported case — not an error),
///   - `FetchOutcome::Failed` for any auth/transport/git2 error.
///
/// Test: unit test `tests::fetch_outcome_skipped_for_local_repo` in this
/// module verifies the Skipped path; Failed and Success paths are exercised
/// by integration tests against real git fixtures.
/// Runs with libgit2's default timeouts, set under the timeout lock (#286).
pub fn fetch_remote_with_outcome(repo: &Repository, remote_name: &str) -> Result<FetchOutcome> {
    // #286: every fetch path sets its timeout under the same lock.
    let _timeout_guard = apply_fetch_timeout(None)?;
    fetch_once(repo, remote_name)
}

/// What one [`fetch_refspecs`] call did (#335).
///
/// Why: `tga pr-commits` reports fetched, timed-out, failed and skipped
/// repositories separately, and [`FetchOutcome`] has no timeout variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundedFetch {
    /// The refspecs were fetched.
    Fetched,
    /// No such remote; nothing was attempted.
    Skipped {
        /// Why the fetch was not attempted.
        reason: String,
    },
    /// The fetch hit the wall-clock deadline or a socket timeout.
    TimedOut {
        /// libgit2's error text, or the deadline that was exceeded.
        error: String,
    },
    /// The fetch failed for another reason (auth, transport, git).
    Failed {
        /// libgit2's error text.
        error: String,
    },
}

/// Fetch only `refspecs` from `remote_name` within the wall-clock `deadline`.
///
/// Why: #329 fetches pull heads (`+refs/pull/*/head:refs/pull/*/head`) into
/// their own namespace, never into `refs/remotes/origin/*`, so the commit
/// extractor's ref walk never sees them. #335: libgit2's socket timeouts bound
/// one silent read, not a transfer that keeps trickling; one repo's fetch ran
/// 2-7 min before failing and the weekly step ran out of time.
/// What: an in-process fetch on the calling thread, so it leaves no thread or
/// process behind. The connect and socket I/O timeouts are set to
/// `socket_timeout` clamped to `deadline` (under the #286 lock). Every libgit2
/// callback (credentials, sideband progress, transfer and indexing progress,
/// ref updates) aborts the fetch once `deadline` has passed. Between two
/// callbacks the longest wait is one socket timeout, so the fetch returns
/// within about `2 * deadline` plus DNS resolution, which libgit2 cannot
/// interrupt. A missing remote is `Skipped`; a deadline abort, socket timeout,
/// or any failure after `deadline` is `TimedOut`; other failures are `Failed`.
/// Nothing is logged at warn level: the caller logs one warning naming the
/// repository.
/// Test: `tests::a_passed_deadline_aborts_the_fetch`,
/// `pr_commit_list_tests::a_stalled_fetch_times_out_and_later_repos_run`.
///
/// # Errors
///
/// [`crate::collect::CollectError::Git`] when the libgit2 timeout options
/// cannot be read or set.
pub fn fetch_refspecs(
    repo: &Repository,
    remote_name: &str,
    refspecs: &[&str],
    socket_timeout: Option<Duration>,
    deadline: Duration,
) -> Result<BoundedFetch> {
    fetch_refspecs_attempt(
        repo,
        remote_name,
        refspecs,
        socket_timeout,
        deadline,
        deadline,
    )
}

/// [`fetch_refspecs`] as one attempt of a retried fetch (#351).
///
/// What: `deadline` is the time left for this attempt; `limit` is the whole
/// per-repository deadline, named in the error when the attempt runs out.
/// Test: `tests::a_passed_deadline_aborts_the_fetch`.
///
/// # Errors
///
/// As [`fetch_refspecs`].
pub(crate) fn fetch_refspecs_attempt(
    repo: &Repository,
    remote_name: &str,
    refspecs: &[&str],
    socket_timeout: Option<Duration>,
    deadline: Duration,
    limit: Duration,
) -> Result<BoundedFetch> {
    // #335: a socket wait longer than the deadline would outlast it.
    let socket = socket_timeout.map_or(deadline, |t| t.min(deadline));
    let _timeout_guard = apply_fetch_timeout(Some(socket))?;
    let started = Instant::now();
    Ok(
        match raw_fetch(repo, remote_name, refspecs, Some(started + deadline)) {
            RawFetch::NoRemote(reason) => BoundedFetch::Skipped { reason },
            RawFetch::Done => BoundedFetch::Fetched,
            RawFetch::Error { deadline_hit, .. } if deadline_hit => BoundedFetch::TimedOut {
                error: format!(
                    "fetch exceeded the {}s per-repository deadline",
                    limit.as_secs_f64()
                ),
            },
            RawFetch::Error { error, .. } => {
                let text = error.to_string();
                let lower = text.to_ascii_lowercase();
                if started.elapsed() >= deadline
                    || lower.contains("timed out")
                    || lower.contains("timeout")
                {
                    BoundedFetch::TimedOut { error: text }
                } else {
                    BoundedFetch::Failed { error: text }
                }
            }
        },
    )
}

/// One `remote.fetch` with no timeout handling; the caller holds the lock
/// returned by [`apply_fetch_timeout`] for its duration (#286).
fn fetch_once(repo: &Repository, remote_name: &str) -> Result<FetchOutcome> {
    Ok(match raw_fetch(repo, remote_name, &[], None) {
        RawFetch::NoRemote(reason) => FetchOutcome::Skipped { reason },
        RawFetch::Done => FetchOutcome::Success {
            remote: remote_name.to_string(),
        },
        RawFetch::Error { error, .. } => {
            // git2 lumps auth, transport, and certificate problems together;
            // treat anything in the auth/transport family as a soft failure
            // but record the error string so the end-of-run summary is useful.
            let kind = if is_auth_or_transport_error(&error) {
                "auth/transport"
            } else {
                "git"
            };
            warn!(
                remote = remote_name,
                error = %error,
                kind,
                "fetch failed — continuing with local refs"
            );
            FetchOutcome::Failed {
                remote: remote_name.to_string(),
                error: error.to_string(),
            }
        }
    })
}

/// The unlogged result of [`raw_fetch`].
enum RawFetch {
    /// The named remote does not exist.
    NoRemote(String),
    /// The fetch succeeded.
    Done,
    /// The fetch failed; `deadline_hit` when a callback aborted it (#335).
    Error {
        error: git2::Error,
        deadline_hit: bool,
    },
}

/// One `remote.fetch` of `refspecs` (empty means the configured ones), aborted
/// from any libgit2 callback once `deadline` has passed (#335).
fn raw_fetch(
    repo: &Repository,
    remote_name: &str,
    refspecs: &[&str],
    deadline: Option<Instant>,
) -> RawFetch {
    let mut remote = match repo.find_remote(remote_name) {
        Ok(r) => r,
        Err(e) => {
            // Most common: local-only repo with no remotes configured.
            info!(
                remote = remote_name,
                error = %e,
                "no matching remote; skipping fetch (local-only repo)"
            );
            return RawFetch::NoRemote("no remote configured".to_string());
        }
    };

    info!("Fetching from remote '{}'", remote_name);

    // #335: `within` is true while the deadline has not passed; the first
    // false sets `hit` so the caller can tell a deadline abort from an error.
    let hit = Cell::new(false);
    let within = || {
        let ok = deadline.is_none_or(|d| Instant::now() < d);
        if !ok {
            hit.set(true);
        }
        ok
    };

    // #6782: libgit2 calls this callback again after every credential the
    // remote rejects, so one that answers with the same source each time never
    // reaches the next one. That is not hypothetical: `Cred::ssh_key_from_agent`
    // succeeds against an `ssh-agent` holding no identities, so a host whose
    // key lives in a file — the ordinary macOS 1Password/keychain setup — spent
    // two minutes re-offering an empty agent to github.com and then reported
    // `Auth (-16)`, never trying `~/.ssh/id_ed25519` at all. The cursor is what
    // advances the chain.
    let cursor = Cell::new(0usize);
    let mut callbacks = RemoteCallbacks::new();
    callbacks.credentials(|_url, username_from_url, allowed_types| {
        if !within() {
            return Err(git2::Error::from_str("fetch deadline exceeded"));
        }
        let (next, cred) =
            non_interactive_credentials(cursor.get(), username_from_url, allowed_types)?;
        cursor.set(next);
        Ok(cred)
    });
    // #335: returning false from any of these aborts the fetch.
    callbacks.sideband_progress(|_| within());
    callbacks.transfer_progress(|_| within());
    callbacks.update_tips(|_, _, _| within());

    let mut fetch_options = FetchOptions::new();
    fetch_options.remote_callbacks(callbacks);

    // #329: empty refspecs use the configured ones.
    let result = remote.fetch(refspecs, Some(&mut fetch_options), None);
    match result {
        Ok(()) => {
            info!(remote = remote_name, "fetch succeeded");
            RawFetch::Done
        }
        Err(error) => RawFetch::Error {
            error,
            deadline_hit: hit.get(),
        },
    }
}

/// Build a [`PerRepoFetch`] by running a tracked fetch for a named repository.
///
/// Why: wraps `fetch_remote_with_outcome` with the repo display name so the
/// returned value is ready to push into [`crate::collect::collector::CollectionStats::fetch_outcomes`].
/// What: runs the fetch with the default [`RetryPolicy`] and a fresh
/// [`RetryBudget`] (#262), then packages the result with `repo_name`.
/// Errors become a `Failed` outcome rather than propagating (consistent with
/// the soft-fail policy for all per-repo operations).
/// Test: covered by the integration test in `collector::tests`.
pub fn fetch_and_record(repo: &Repository, repo_name: &str, remote_name: &str) -> PerRepoFetch {
    fetch_and_record_with_retry(
        repo,
        repo_name,
        remote_name,
        RetryPolicy::default(),
        &mut RetryBudget::default(),
        None,
    )
    .0
}

/// [`fetch_and_record`] with an explicit retry policy and per-run budget.
///
/// Why (#262): one connect stall used to fail a repo, and the stale-data
/// refusal then failed the whole collect. The pipeline shares one
/// [`RetryBudget`] across its sequential repo loop.
/// What: retries the single `remote.fetch` via [`fetch_with_retry`], sleeping
/// on the calling thread between attempts. Returns the record and the number
/// of attempts made.
/// `timeout` bounds each attempt's connect and each socket read/write (#269);
/// `None` restores libgit2's defaults.
/// Test: `retry::tests::real_connection_refused_is_retried_to_exhaustion`,
/// `tests::stalled_remote_times_out_and_is_retried`.
pub fn fetch_and_record_with_retry(
    repo: &Repository,
    repo_name: &str,
    remote_name: &str,
    policy: RetryPolicy,
    budget: &mut RetryBudget,
    timeout: Option<Duration>,
) -> (PerRepoFetch, u32) {
    // #269: enforce fetch_timeout_secs so an unreachable remote fails instead
    // of hanging; the timeout error is transient, so #262's retry still applies.
    let _timeout_guard = match apply_fetch_timeout(timeout) {
        Ok(guard) => guard,
        Err(e) => {
            return (
                PerRepoFetch {
                    repo: repo_name.to_string(),
                    outcome: FetchOutcome::Failed {
                        remote: remote_name.to_string(),
                        error: format!("failed to set fetch timeout: {e}"),
                    },
                },
                0,
            )
        }
    };
    // #262: the retry loop wraps exactly one fetch per attempt.
    let (outcome, attempts) = fetch_with_retry(
        || {
            // #286: fetch_once, because this function already holds the lock.
            fetch_once(repo, remote_name).unwrap_or_else(|e| FetchOutcome::Failed {
                remote: remote_name.to_string(),
                error: e.to_string(),
            })
        },
        policy,
        budget,
        std::thread::sleep,
    );
    (
        PerRepoFetch {
            repo: repo_name.to_string(),
            outcome,
        },
        attempts,
    )
}

/// One non-interactive place a credential can come from.
///
/// Why (#6782): the chain used to be `if` arms inside one function, which is
/// only expressible as "the first source that yields anything". libgit2 asks
/// again after each rejection, so what it actually needs is an ordered list it
/// can be walked through — the same order, addressable by position.
#[derive(Clone, Copy)]
enum CredSource {
    /// A key held by a running `ssh-agent`.
    Agent,
    /// A private key file under `~/.ssh/`, by basename.
    KeyFile(&'static str),
    /// `GITHUB_TOKEN` / `GH_TOKEN` as an HTTPS password.
    GithubToken,
    /// The platform credential helper (`osxkeychain`, `store`, …).
    Helper,
}

/// The sources tried, in order, most specific first.
const CRED_CHAIN: [CredSource; 5] = [
    CredSource::Agent,
    CredSource::KeyFile("id_ed25519"),
    CredSource::KeyFile("id_rsa"),
    CredSource::GithubToken,
    CredSource::Helper,
];

/// The next usable credential at or after `from` in [`CRED_CHAIN`], and the
/// position the caller should resume from.
///
/// Why: `RemoteCallbacks::credentials` is re-entered after every credential the
/// remote rejects. Answering from a cursor rather than from the top is what
/// turns the chain into a real fallback sequence — before #6782 it was a loop,
/// because `Cred::ssh_key_from_agent` succeeds against an agent holding no
/// identities and so was re-offered until libgit2 gave up.
/// What: scans forward for the first source whose `allowed_types` the remote
/// permits and that can actually build a `Cred`, and returns it with the index
/// after it. Sources that cannot apply are skipped without consuming a turn.
/// Never prompts: a key file is passed with no passphrase, so an encrypted one
/// fails here rather than blocking on stdin.
/// Test: `tests::the_credential_chain_advances_rather_than_repeating`.
fn non_interactive_credentials(
    from: usize,
    username_from_url: Option<&str>,
    allowed_types: CredentialType,
) -> std::result::Result<(usize, Cred), git2::Error> {
    let username = username_from_url.unwrap_or("git");

    for (index, source) in CRED_CHAIN.iter().enumerate().skip(from) {
        let cred = match source {
            CredSource::Agent if allowed_types.contains(CredentialType::SSH_KEY) => {
                Cred::ssh_key_from_agent(username).ok()
            }
            CredSource::KeyFile(name) if allowed_types.contains(CredentialType::SSH_KEY) => {
                home_dir()
                    .map(|home| home.join(".ssh").join(name))
                    .filter(|key| key.exists())
                    .and_then(|key| {
                        // git2 needs a passphrase parameter even for unencrypted
                        // keys; None forces non-interactive behaviour.
                        Cred::ssh_key(username, None, key.as_path(), None).ok()
                    })
            }
            // The canonical `x-access-token` username GitHub expects for PAT /
            // GitHub App token authentication over HTTPS.
            CredSource::GithubToken
                if allowed_types.contains(CredentialType::USER_PASS_PLAINTEXT) =>
            {
                std::env::var(trusty_common::env_vars::ENV_GITHUB_TOKEN)
                    .or_else(|_| std::env::var("GH_TOKEN"))
                    .ok()
                    .and_then(|token| Cred::userpass_plaintext("x-access-token", &token).ok())
            }
            CredSource::Helper if allowed_types.contains(CredentialType::DEFAULT) => {
                Cred::default().ok()
            }
            _ => None,
        };
        if let Some(cred) = cred {
            return Ok((index + 1, cred));
        }
    }

    Err(git2::Error::from_str(
        "no non-interactive credentials available \
         (tried SSH agent, ~/.ssh/id_ed25519, ~/.ssh/id_rsa, \
         GITHUB_TOKEN/GH_TOKEN env, platform credential helper)",
    ))
}

/// Best-effort home-directory lookup using `$HOME`.
///
/// We deliberately avoid pulling in the `home` / `dirs` crate for one
/// path lookup; `$HOME` is set on every supported platform.
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// libgit2's own timeouts, read once before the first override (#269).
static LIBGIT2_DEFAULT_TIMEOUTS: Mutex<Option<(i32, i32)>> = Mutex::new(None);

/// Set libgit2's server connect and socket I/O timeouts for the next fetch.
///
/// Why (#269): `fetch_timeout_secs` was logged but never applied, so a remote
/// that never answers hung `tga collect`. libgit2 exposes the timeouts only as
/// process-global options.
/// What: `Some(d)` sets both timeouts to `d` (clamped to `1..=i32::MAX` ms);
/// `None` restores the values libgit2 had before the first override. Returns
/// the held lock: the caller keeps it for the whole fetch, so a concurrent
/// fetch cannot change the timeout under it. The pipeline fetches repos one at
/// a time, so holding it costs nothing there.
/// Test: `tests::stalled_remote_times_out_and_is_retried`.
fn apply_fetch_timeout(
    timeout: Option<Duration>,
) -> Result<MutexGuard<'static, Option<(i32, i32)>>> {
    let mut defaults = LIBGIT2_DEFAULT_TIMEOUTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // SAFETY: libgit2 stores these options as plain ints. Every tga write goes
    // through this mutex, and every timed fetch holds it until it returns.
    unsafe {
        let (connect_ms, io_ms) = match *defaults {
            Some(d) => d,
            None => {
                let d = (
                    git2::opts::get_server_connect_timeout_in_milliseconds()?,
                    git2::opts::get_server_timeout_in_milliseconds()?,
                );
                *defaults = Some(d);
                d
            }
        };
        let (connect_ms, io_ms) = match timeout {
            Some(d) => {
                // #351: round up, so a socket timeout never fires before the
                // deadline it was clamped to.
                let ms = i32::try_from(d.as_nanos().div_ceil(1_000_000))
                    .unwrap_or(i32::MAX)
                    .max(1);
                (ms, ms)
            }
            None => (connect_ms, io_ms),
        };
        git2::opts::set_server_connect_timeout_in_milliseconds(connect_ms)?;
        git2::opts::set_server_timeout_in_milliseconds(io_ms)?;
    }
    Ok(defaults)
}

/// Classify an error as an auth/transport failure suitable for soft-failing.
fn is_auth_or_transport_error(e: &git2::Error) -> bool {
    matches!(
        e.class(),
        git2::ErrorClass::Ssh
            | git2::ErrorClass::Http
            | git2::ErrorClass::Net
            | git2::ErrorClass::Callback
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why: local-only repos (no remotes) are a valid configuration; the
    /// fetch path must return Skipped rather than an error.
    /// What: creates a temp in-memory git repo with no remotes, calls
    /// `fetch_remote_with_outcome`, and asserts the Skipped variant.
    /// Test: this test itself.
    #[test]
    fn fetch_outcome_skipped_for_local_repo() {
        let td = tempfile::tempdir().expect("tempdir");
        let repo = git2::Repository::init(td.path()).expect("init");
        // No remote configured → expect Skipped.
        let outcome =
            fetch_remote_with_outcome(&repo, "origin").expect("no error expected from soft-fail");
        assert!(
            matches!(outcome, FetchOutcome::Skipped { .. }),
            "expected Skipped, got {outcome:?}"
        );
    }

    /// Why: ensure that `fetch_and_record` wraps the outcome with the correct
    /// repo name without panicking.
    /// What: uses the same local-only repo and verifies PerRepoFetch.repo field.
    /// Test: this test itself.
    #[test]
    fn fetch_and_record_sets_repo_name() {
        let td = tempfile::tempdir().expect("tempdir");
        let repo = git2::Repository::init(td.path()).expect("init");
        let prf = fetch_and_record(&repo, "my-repo", "origin");
        assert_eq!(prf.repo, "my-repo");
        assert!(
            matches!(prf.outcome, FetchOutcome::Skipped { .. }),
            "expected Skipped, got {:?}",
            prf.outcome
        );
    }

    /// Why: the end-of-run fetch summary must include `Failed` entries for
    /// repos whose remote exists but cannot be reached.  This test proves that
    /// `fetch_remote_with_outcome` returns a `Failed` variant (not a panic or
    /// an `Err`) when the remote's URL is unreachable.
    /// What: creates two git repos, adds repo-b as an "origin" remote on
    /// repo-a, then deletes repo-b so the URL is valid-looking but the target
    /// directory is gone.  The fetch attempt against that dead path must
    /// produce `FetchOutcome::Failed`.
    /// Test: this test itself — covers the `Failed` branch of
    /// `fetch_remote_with_outcome` and by extension `fetch_and_record`.
    #[test]
    fn fetch_remote_with_outcome_returns_failed_for_dead_remote() {
        let td_remote = tempfile::tempdir().expect("tempdir for remote");
        // Initialise a bare remote repo so git2 can point an origin at a valid path.
        let _remote = git2::Repository::init_bare(td_remote.path()).expect("init bare");

        let td_local = tempfile::tempdir().expect("tempdir for local");
        let local = git2::Repository::init(td_local.path()).expect("init local");

        // Set the origin remote to the path of the bare repo, then remove it
        // to make the URL dead without being syntactically invalid.
        let remote_url = td_remote.path().to_str().expect("valid utf8").to_string();
        local
            .remote("origin", &remote_url)
            .expect("add remote origin");
        // Drop td_remote explicitly to delete the directory.
        drop(td_remote);
        // Reopen local after remote dir is gone.
        let local2 = git2::Repository::open(td_local.path()).expect("reopen local");

        let outcome = fetch_remote_with_outcome(&local2, "origin")
            .expect("no Err — soft-fail policy means we return Ok(Failed)");
        assert!(
            matches!(outcome, FetchOutcome::Failed { .. }),
            "expected Failed for dead remote path, got {outcome:?}"
        );

        // Also verify the fetch_and_record wrapper preserves the repo name.
        let local3 = git2::Repository::open(td_local.path()).expect("reopen local 3");
        let prf = fetch_and_record(&local3, "dead-remote-repo", "origin");
        assert_eq!(prf.repo, "dead-remote-repo");
        assert!(
            matches!(prf.outcome, FetchOutcome::Failed { .. }),
            "expected Failed in PerRepoFetch, got {:?}",
            prf.outcome
        );
    }

    /// The error libgit2 returns when it has no transport for a URL's scheme.
    ///
    /// #6782: this is the string 59 client repositories hit, and the one thing
    /// an SSH remote must never produce — it means libssh2 was never linked in,
    /// so no credential this module offers was ever consulted.
    const NO_TRANSPORT: &str = "unsupported URL protocol";

    /// A loopback port with nothing listening, so a connect attempt is refused
    /// immediately rather than waiting out a TCP timeout.
    fn closed_loopback_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);
        port
    }

    /// Run a tracked fetch against `url` and return the recorded failure text.
    fn fetch_error_for(url: &str) -> String {
        let td = tempfile::tempdir().expect("tempdir");
        let repo = git2::Repository::init(td.path()).expect("init");
        repo.remote("origin", url).expect("add remote origin");
        match fetch_remote_with_outcome(&repo, "origin").expect("soft-fail returns Ok") {
            FetchOutcome::Failed { error, .. } => error,
            other => panic!("expected Failed for unreachable {url}, got {other:?}"),
        }
    }

    /// Why (#6782): with the SSH transport linked, the credential chain ran for
    /// the first time and looped. `Cred::ssh_key_from_agent` succeeds against an
    /// `ssh-agent` holding no identities, and the callback answered from the top
    /// of the chain every time libgit2 re-entered it, so `~/.ssh/id_ed25519` was
    /// never reached — a real fetch spent 120 s re-offering an empty agent to
    /// github.com and then reported `class=Ssh (23); code=Auth (-16)`.
    /// What: walks the chain from every position and asserts each answer
    /// advances the cursor, so the sequence is finite whatever this machine
    /// happens to hold. Environment-independent by construction: it asserts the
    /// advance, never which source answered.
    /// Test: this is the test.
    #[test]
    fn the_credential_chain_advances_rather_than_repeating() {
        let allowed =
            CredentialType::SSH_KEY | CredentialType::USER_PASS_PLAINTEXT | CredentialType::DEFAULT;

        let mut cursor = 0usize;
        let mut answers = 0usize;
        while let Ok((next, _cred)) = non_interactive_credentials(cursor, Some("git"), allowed) {
            assert!(
                next > cursor,
                "the callback answered without advancing: cursor {cursor} -> {next}"
            );
            cursor = next;
            answers += 1;
            assert!(
                answers <= CRED_CHAIN.len(),
                "the chain answered more times than it has sources"
            );
        }
        assert!(
            cursor <= CRED_CHAIN.len(),
            "the cursor ran past the chain: {cursor}"
        );
    }

    /// Why (#6782): tga's `git2` was built without the `ssh` feature, so
    /// libgit2 rejected every `ssh://` remote before the credential callback
    /// above ran. The audit then walked whatever the clone-time refs held and
    /// reported success.
    /// What: points `origin` at an `ssh://` URL on a closed loopback port and
    /// asserts the recorded failure is a connect/auth failure, not libgit2
    /// declining the scheme. Pre-fix this asserts against `unsupported URL
    /// protocol; class=Net (12)`.
    /// Test: this is the test.
    #[test]
    fn an_ssh_url_reaches_the_ssh_transport() {
        let url = format!(
            "ssh://git@127.0.0.1:{}/org/repo.git",
            closed_loopback_port()
        );
        let error = fetch_error_for(&url);
        assert!(
            !error.contains(NO_TRANSPORT),
            "ssh:// remote was rejected for want of a transport, not for want of a \
             reachable host: {error}"
        );
    }

    /// Why (#6782): the scp-style spelling `git@host:org/repo.git` is what
    /// `git clone` writes for a GitHub SSH remote, so it is the form the client
    /// audit actually carried. libgit2 parses it into the same SSH transport,
    /// which means it fails the same way when that transport is absent.
    /// What: points `origin` at a scp-style URL on loopback and asserts the
    /// failure is not the missing-transport error.
    /// Test: this is the test.
    #[test]
    fn an_scp_style_remote_reaches_the_ssh_transport() {
        let error = fetch_error_for("git@127.0.0.1:org/repo.git");
        assert!(
            !error.contains(NO_TRANSPORT),
            "scp-style remote was rejected for want of a transport, not for want of a \
             reachable host: {error}"
        );
    }

    /// Why (#269): `fetch_timeout_secs` was logged but never applied, so a
    /// remote that accepts the connection and then never answers hung the
    /// fetch forever.
    /// What: a loopback listener accepts and holds every connection without
    /// replying. A fetch with a 1 s timeout and 2 attempts must fail within the
    /// 30 s watchdog, retry once (#262), and record a retryable error.
    /// Test: this test itself.
    #[test]
    fn stalled_remote_times_out_and_is_retried() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("local addr").port();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming().flatten() {
                held.push(stream);
            }
        });
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let td = tempfile::tempdir().expect("tempdir");
            let repo = git2::Repository::init(td.path()).expect("init");
            let url = format!("http://127.0.0.1:{port}/org/repo.git");
            repo.remote("origin", &url).expect("remote");
            let policy = RetryPolicy {
                max_attempts: 2,
                base: Duration::from_millis(1),
                cap: Duration::from_millis(1),
            };
            let result = fetch_and_record_with_retry(
                &repo,
                "stalled",
                "origin",
                policy,
                &mut RetryBudget::default(),
                Some(Duration::from_secs(1)),
            );
            let _ = tx.send(result);
        });
        let (prf, attempts) = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("fetch hung past 30 s: fetch_timeout_secs not enforced");
        assert_eq!(attempts, 2, "{:?}", prf.outcome);
        match prf.outcome {
            FetchOutcome::Failed { error, .. } => {
                let first = error.trim_end_matches(" (after 2 attempts)");
                assert!(
                    crate::collect::git::retry::is_retryable_fetch_error(first),
                    "{error}"
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    /// Why (#335): socket timeouts never end a transfer that keeps receiving
    /// data, so the wall-clock deadline is enforced from libgit2's callbacks.
    /// What: fetches a pull head from a local path remote with a zero deadline.
    /// The first callback must abort the fetch, report `TimedOut` naming the
    /// deadline, and leave the pull ref unwritten. With a generous deadline the
    /// same fetch succeeds, so the abort is the deadline's doing.
    /// Test: this test itself.
    #[test]
    fn a_passed_deadline_aborts_the_fetch() {
        let src_dir = tempfile::tempdir().expect("tempdir");
        let src = git2::Repository::init(src_dir.path()).expect("init src");
        let sig = git2::Signature::now("Ada", "ada@example.com").expect("sig");
        let tree = src
            .find_tree(src.treebuilder(None).expect("tb").write().expect("tree"))
            .expect("find tree");
        let head = src
            .commit(None, &sig, &sig, "c0", &tree, &[])
            .expect("commit");
        src.reference("refs/pull/1/head", head, true, "fixture")
            .expect("pull ref");

        let clone_dir = tempfile::tempdir().expect("tempdir");
        let clone = git2::Repository::init(clone_dir.path()).expect("init clone");
        let url = src_dir.path().to_str().expect("utf-8 path");
        clone.remote("origin", url).expect("remote");
        let spec = ["+refs/pull/*/head:refs/pull/*/head"];

        let got = fetch_refspecs(&clone, "origin", &spec, None, Duration::ZERO).expect("fetch");
        match got {
            BoundedFetch::TimedOut { error } => assert!(error.contains("deadline"), "{error}"),
            other => panic!("expected TimedOut, got {other:?}"),
        }
        assert!(clone.find_reference("refs/pull/1/head").is_err());

        let got =
            fetch_refspecs(&clone, "origin", &spec, None, Duration::from_secs(60)).expect("fetch");
        assert_eq!(got, BoundedFetch::Fetched);
        assert!(clone.find_reference("refs/pull/1/head").is_ok());
    }
}
