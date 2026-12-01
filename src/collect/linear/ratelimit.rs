//! Linear rate-limit decisions for the bulk sender (#300).
//!
//! Why: #300 — a Linear 429 read only `Retry-After`, so a 429 without it
//! fell back to the 1/2/4 s policy backoff and failed in seconds, and no
//! log said which limit was hit. Bulk walks also sent at full speed until
//! the server refused them.
//! What: pure functions over response headers: the wait before a retry
//! ([`throttle_wait`]), the pause between paced requests ([`pace_delay`]),
//! and the warn line a throttle writes ([`log_throttle`]). Header names are
//! the ones Linear documents (<https://linear.app/developers/rate-limiting>):
//! `Retry-After` (seconds) and `X-RateLimit-{Requests,Complexity,
//! Endpoint-Requests}-{Remaining,Reset}`, the reset in UTC epoch ms.
//! Test: `ratelimit_tests.rs`.

use std::time::Duration;

use reqwest::header::HeaderMap;
use tracing::warn;

use crate::collect::errors::CollectError;

/// Longest single wait taken from Linear's headers.
///
/// Linear's windows are one hour long, so a reset further out than that is
/// a bad header, not a real window. The client's run-wide
/// [`crate::collect::jira::retry::RetryBudget`] still bounds the total.
pub(super) const MAX_THROTTLE_WAIT: Duration = Duration::from_secs(3600);

/// Requests left in a window at or below which the sender paces.
pub(super) const PACE_LOW_WATER: i64 = 100;

/// Longest pause between two paced requests.
pub(super) const MAX_PACE_DELAY: Duration = Duration::from_secs(60);

/// Longest header value or GraphQL code a log line carries.
const MAX_LOGGED_VALUE_CHARS: usize = 64;

/// Placeholder logged for a GraphQL code that is not a plain identifier.
const UNRECOGNISED_CODE: &str = "<unrecognised>";

/// The wait before retrying a throttled response.
///
/// Why: #300 AC1 — a 429 without `Retry-After` must still wait for the
/// window Linear says is exhausted, not retry in 1 s and fail.
/// What: `Retry-After` when it parses as whole seconds, else
/// a non-zero [`ratelimit_reset_delay`], capped at [`MAX_THROTTLE_WAIT`].
/// `None` when neither header is usable or the reset has passed;
/// `with_retry` then uses the policy backoff.
/// Test: `a_429_with_only_reset_headers_waits_the_reset_delay`,
/// `retry_after_wins_over_the_reset_headers`,
/// `unparsable_retry_after_falls_through_to_the_reset_headers`,
/// `no_usable_header_falls_back_to_the_policy_backoff`,
/// `the_wait_is_capped_at_one_window`,
/// `an_elapsed_reset_falls_back_to_the_policy_backoff`.
pub(super) fn throttle_wait(headers: &HeaderMap, now_ms: i64) -> Option<Duration> {
    retry_after(headers)
        // #300: an elapsed reset (or clock skew) is no hint at all; fall back
        // to the policy backoff. Only an explicit `Retry-After: 0` means "now".
        .or_else(|| ratelimit_reset_delay(headers, now_ms).filter(|wait| !wait.is_zero()))
        .map(|wait| wait.min(MAX_THROTTLE_WAIT))
}

/// The `Throttled` error for a 429/503 or a RATELIMITED 400, after the
/// warn line that records it.
///
/// Why: #300 — one place turns a throttled response into the wait
/// `with_retry` honours and the log an operator reads.
/// What: computes [`throttle_wait`], writes [`log_throttle`] with the
/// [`RateLimitSnapshot`] and the body's [`graphql_error_code`], and returns
/// [`CollectError::Throttled`] carrying the wait as `retry_after`. The body
/// is read only for its error code.
/// Test: `a_429_past_the_retry_policy_is_an_error`,
/// `a_far_reset_is_bounded_by_the_retry_budget_and_fails`.
pub(super) fn throttled_error(
    status: u16,
    headers: &HeaderMap,
    body: &str,
    now_ms: i64,
) -> CollectError {
    let wait = throttle_wait(headers, now_ms);
    let code = graphql_error_code(body);
    log_throttle(
        status,
        &RateLimitSnapshot::from_headers(headers),
        code.as_deref(),
        wait,
    );
    CollectError::Throttled {
        status,
        retry_after: wait,
    }
}

/// The pause before the next request when a request window runs low.
///
/// Why: #300 AC3 — a bulk walk should slow down before Linear refuses it,
/// not burst into a 429.
/// What: for the `requests` and `endpoint-requests` windows whose
/// `Remaining` is at most [`PACE_LOW_WATER`], the time to the window's
/// `Reset` divided by `Remaining + 1`, so the requests left spread over
/// the window. The longest such pause, capped at [`MAX_PACE_DELAY`].
/// `None` when no window is low, the headers are absent, or the reset has
/// passed.
/// Test: `pace_delay_spreads_the_requests_left_over_the_window`,
/// `pace_delay_takes_the_tighter_request_window`.
pub(super) fn pace_delay(headers: &HeaderMap, now_ms: i64) -> Option<Duration> {
    ["requests", "endpoint-requests"]
        .into_iter()
        .filter_map(|w| {
            let remaining = header_i64(headers, &format!("x-ratelimit-{w}-remaining"))?;
            if remaining > PACE_LOW_WATER {
                return None;
            }
            let reset = header_i64(headers, &format!("x-ratelimit-{w}-reset"))?;
            let until_reset = u64::try_from(reset.saturating_sub(now_ms)).ok()?;
            let slots = u64::try_from(remaining.max(0)).unwrap_or(0) + 1;
            Some(until_reset / slots)
        })
        .max()
        .filter(|ms| *ms > 0)
        .map(|ms| Duration::from_millis(ms).min(MAX_PACE_DELAY))
}

/// `Retry-After` in whole seconds, when present and parseable.
pub(super) fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

/// The rate-limit header values a throttle log records.
///
/// Reads only the named rate-limit headers, so no other header — and no
/// credential — can reach the log through it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct RateLimitSnapshot {
    pub(super) retry_after: Option<String>,
    pub(super) requests_remaining: Option<String>,
    pub(super) requests_reset: Option<String>,
    pub(super) complexity_remaining: Option<String>,
    pub(super) complexity_reset: Option<String>,
}

impl RateLimitSnapshot {
    /// Read the snapshot from response headers; each value is clipped to
    /// [`MAX_LOGGED_VALUE_CHARS`].
    pub(super) fn from_headers(headers: &HeaderMap) -> Self {
        let read = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(|v| v.trim().chars().take(MAX_LOGGED_VALUE_CHARS).collect())
        };
        Self {
            retry_after: read("retry-after"),
            requests_remaining: read("x-ratelimit-requests-remaining"),
            requests_reset: read("x-ratelimit-requests-reset"),
            complexity_remaining: read("x-ratelimit-complexity-remaining"),
            complexity_reset: read("x-ratelimit-complexity-reset"),
        }
    }
}

/// The first GraphQL `errors[].extensions.code` of a Linear error body.
///
/// A code that is not a short `[A-Za-z0-9_]` identifier is replaced by
/// `<unrecognised>`, so a body cannot put free text into the log.
/// `None` when the body is not JSON or carries no code.
/// Test: `graphql_error_code_reads_only_an_identifier`.
pub(super) fn graphql_error_code(body: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(body).ok()?;
    let code = value["errors"]
        .as_array()?
        .iter()
        .find_map(|e| e["extensions"]["code"].as_str())?;
    let plain = !code.is_empty()
        && code.len() <= MAX_LOGGED_VALUE_CHARS
        && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    Some(if plain { code } else { UNRECOGNISED_CODE }.to_string())
}

/// Write the warn line for a throttled response.
///
/// Why: #300 AC2 — the operator must be able to tell which limit was hit
/// and how long tga will wait.
/// What: one `warn!` with the status, `Retry-After`, the requests and
/// complexity `Remaining`/`Reset` values, the GraphQL code and the wait in
/// ms; `-` marks an absent value. Nothing else is logged.
/// Test: `throttle_log_records_the_header_values_and_never_the_key`.
pub(super) fn log_throttle(
    status: u16,
    snapshot: &RateLimitSnapshot,
    code: Option<&str>,
    wait: Option<Duration>,
) {
    let shown = |v: &Option<String>| v.clone().unwrap_or_else(|| "-".to_string());
    let wait_ms = wait.map_or_else(
        || "policy-backoff".to_string(),
        |w| w.as_millis().to_string(),
    );
    warn!(
        status,
        retry_after = %shown(&snapshot.retry_after),
        requests_remaining = %shown(&snapshot.requests_remaining),
        requests_reset = %shown(&snapshot.requests_reset),
        complexity_remaining = %shown(&snapshot.complexity_remaining),
        complexity_reset = %shown(&snapshot.complexity_reset),
        graphql_code = %code.unwrap_or("-"),
        wait_ms = %wait_ms,
        "Linear rate limit hit; waiting before retry"
    );
}

/// Whether a Linear error body carries a `RATELIMITED` GraphQL error code
/// (#190 step 3). Linear's rate-limit documentation: HTTP 400 with
/// `errors[].extensions.code = "RATELIMITED"`.
pub(super) fn is_ratelimited(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["errors"].as_array().cloned())
        .is_some_and(|errors| {
            errors
                .iter()
                .any(|e| e["extensions"]["code"].as_str() == Some("RATELIMITED"))
        })
}

/// The wait until the exhausted Linear rate-limit window resets.
///
/// Why: #190 step 3 — retrying a RATELIMITED request before its window
/// resets only spends the retry budget.
/// What: for each window Linear documents (`X-RateLimit-Requests-*`,
/// `X-RateLimit-Complexity-*`, `X-RateLimit-Endpoint-Requests-*`) whose
/// `Remaining` header is 0 or less, the time from `now_ms` to its `Reset`
/// header (UTC epoch milliseconds); the longest such wait, never negative.
/// `None` when no window reports itself exhausted, so the policy's own
/// backoff applies. The retry budget still caps the sleep.
/// Test: `ratelimited_retry_waits_for_the_exhausted_window_reset`,
/// `a_429_with_only_reset_headers_waits_the_reset_delay`.
pub(super) fn ratelimit_reset_delay(headers: &HeaderMap, now_ms: i64) -> Option<Duration> {
    ["requests", "complexity", "endpoint-requests"]
        .into_iter()
        .filter(|w| {
            header_i64(headers, &format!("x-ratelimit-{w}-remaining")).is_some_and(|r| r <= 0)
        })
        .filter_map(|w| header_i64(headers, &format!("x-ratelimit-{w}-reset")))
        .map(|reset| u64::try_from(reset.saturating_sub(now_ms)).unwrap_or(0))
        .max()
        .map(Duration::from_millis)
}

/// A header parsed as a signed integer; `None` when absent or unparsable.
fn header_i64(headers: &HeaderMap, name: &str) -> Option<i64> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<i64>().ok())
}

#[cfg(test)]
#[path = "ratelimit_tests.rs"]
mod tests;
