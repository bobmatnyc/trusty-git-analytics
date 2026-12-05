//! Tests for the #300 rate-limit decisions. Pure: no mock server, so they
//! run where a test cannot bind a port.

use super::*;
use crate::collect::jira::retry::{with_retry, RetryBudget, RetryPolicy};
use reqwest::header::{HeaderName, HeaderValue};

/// A fixed "now" in UTC epoch milliseconds.
const NOW_MS: i64 = 1_800_000_000_000;

/// A key-shaped secret no log line may carry.
const FAKE_API_KEY: &str = "fake-key-300-SecretThatMustNeverBeLogged0000";

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("header name"),
            HeaderValue::from_str(value).expect("header value"),
        );
    }
    map
}

fn at(offset_ms: i64) -> String {
    (NOW_MS + offset_ms).to_string()
}

/// #300 AC1: a 429 with no `Retry-After` waits for the exhausted window's
/// reset, not the 1 s policy backoff. A window with requests left does not
/// set the wait.
#[test]
fn a_429_with_only_reset_headers_waits_the_reset_delay() {
    let h = headers(&[
        ("X-RateLimit-Requests-Remaining", "0"),
        ("X-RateLimit-Requests-Reset", &at(90_000)),
        ("X-RateLimit-Complexity-Remaining", "900"),
        ("X-RateLimit-Complexity-Reset", &at(600_000)),
    ]);
    assert_eq!(throttle_wait(&h, NOW_MS), Some(Duration::from_secs(90)));
}

/// #300 AC1: `Retry-After` is the server's own answer and wins.
#[test]
fn retry_after_wins_over_the_reset_headers() {
    let h = headers(&[
        ("Retry-After", "7"),
        ("X-RateLimit-Requests-Remaining", "0"),
        ("X-RateLimit-Requests-Reset", &at(90_000)),
    ]);
    assert_eq!(throttle_wait(&h, NOW_MS), Some(Duration::from_secs(7)));
}

/// An unparsable `Retry-After` (here an HTTP-date) falls through to the
/// reset headers instead of to the policy backoff.
#[test]
fn unparsable_retry_after_falls_through_to_the_reset_headers() {
    let h = headers(&[
        ("Retry-After", "Wed, 21 Oct 2026 07:28:00 GMT"),
        ("X-RateLimit-Requests-Remaining", "0"),
        ("X-RateLimit-Requests-Reset", &at(30_000)),
    ]);
    assert_eq!(throttle_wait(&h, NOW_MS), Some(Duration::from_secs(30)));
}

/// #300 critic finding: a reset already passed (elapsed window or clock
/// skew) is no wait at all, so it falls back to the policy backoff instead of
/// four back-to-back retries. An explicit `Retry-After: 0` still means "now".
#[test]
fn an_elapsed_reset_falls_back_to_the_policy_backoff() {
    let passed = headers(&[
        ("X-RateLimit-Requests-Remaining", "0"),
        ("X-RateLimit-Requests-Reset", &at(-5_000)),
    ]);
    assert_eq!(throttle_wait(&passed, NOW_MS), None);
    let now = headers(&[
        ("X-RateLimit-Requests-Remaining", "0"),
        ("X-RateLimit-Requests-Reset", &at(0)),
    ]);
    assert_eq!(throttle_wait(&now, NOW_MS), None);
    let retry_now = headers(&[
        ("Retry-After", "0"),
        ("X-RateLimit-Requests-Remaining", "0"),
        ("X-RateLimit-Requests-Reset", &at(-5_000)),
    ]);
    assert_eq!(throttle_wait(&retry_now, NOW_MS), Some(Duration::ZERO));
}

/// Fallback: no usable header is `None`, so `with_retry` uses the policy's
/// exponential backoff.
#[test]
fn no_usable_header_falls_back_to_the_policy_backoff() {
    assert_eq!(throttle_wait(&HeaderMap::new(), NOW_MS), None);
    let garbage = headers(&[
        ("Retry-After", "soon"),
        ("X-RateLimit-Requests-Remaining", "12"),
        ("X-RateLimit-Requests-Reset", &at(90_000)),
        ("X-RateLimit-Complexity-Remaining", "0"),
        ("X-RateLimit-Complexity-Reset", "not-a-number"),
    ]);
    assert_eq!(throttle_wait(&garbage, NOW_MS), None);
}

/// Cap: no header can ask for more than one Linear window.
#[test]
fn the_wait_is_capped_at_one_window() {
    let retry_after = headers(&[("Retry-After", "86400")]);
    assert_eq!(throttle_wait(&retry_after, NOW_MS), Some(MAX_THROTTLE_WAIT));
    let reset = headers(&[
        ("X-RateLimit-Requests-Remaining", "0"),
        ("X-RateLimit-Requests-Reset", &at(86_400_000)),
    ]);
    assert_eq!(throttle_wait(&reset, NOW_MS), Some(MAX_THROTTLE_WAIT));
    assert_eq!(MAX_THROTTLE_WAIT, Duration::from_secs(3600));
}

/// #300 AC3: every budget level spreads the requests left over the time to
/// the reset — a full window paces lightly, a low one heavily; the pause is
/// capped; a reset already passed does not pause.
#[test]
fn pace_delay_spreads_the_requests_left_over_the_window() {
    // 4,999 left, one hour to the reset: 3,600 s / 5,000 slots = 720 ms.
    let healthy = headers(&[
        ("X-RateLimit-Requests-Remaining", "4999"),
        ("X-RateLimit-Requests-Reset", &at(3_600_000)),
    ]);
    assert_eq!(
        pace_delay(&healthy, NOW_MS),
        Some(Duration::from_millis(720))
    );

    // 99 left, 100 s to the reset: one request per second.
    let low = headers(&[
        ("X-RateLimit-Requests-Remaining", "99"),
        ("X-RateLimit-Requests-Reset", &at(100_000)),
    ]);
    assert_eq!(pace_delay(&low, NOW_MS), Some(Duration::from_secs(1)));

    let empty = headers(&[
        ("X-RateLimit-Requests-Remaining", "0"),
        ("X-RateLimit-Requests-Reset", &at(3_600_000)),
    ]);
    assert_eq!(pace_delay(&empty, NOW_MS), Some(MAX_PACE_DELAY));

    let passed = headers(&[
        ("X-RateLimit-Requests-Remaining", "0"),
        ("X-RateLimit-Requests-Reset", &at(-1_000)),
    ]);
    assert_eq!(pace_delay(&passed, NOW_MS), None);
    assert_eq!(pace_delay(&HeaderMap::new(), NOW_MS), None);
}

/// The endpoint request window paces too; the longer pause wins.
#[test]
fn pace_delay_takes_the_tighter_request_window() {
    let h = headers(&[
        ("X-RateLimit-Requests-Remaining", "99"),
        ("X-RateLimit-Requests-Reset", &at(100_000)),
        ("X-RateLimit-Endpoint-Requests-Remaining", "9"),
        ("X-RateLimit-Endpoint-Requests-Reset", &at(50_000)),
    ]);
    assert_eq!(pace_delay(&h, NOW_MS), Some(Duration::from_secs(5)));
}

/// #300 criterion 3 (a): a budget far above the old 100-request low-water
/// mark still paces when the reset is near, so a burst cannot drain the
/// window before it resets.
#[test]
fn pace_delay_paces_an_ample_budget_with_a_near_reset() {
    // 999 left, 100 s to the reset: 100 s / 1,000 slots = 100 ms.
    let h = headers(&[
        ("X-RateLimit-Requests-Remaining", "999"),
        ("X-RateLimit-Requests-Reset", &at(100_000)),
    ]);
    assert_eq!(pace_delay(&h, NOW_MS), Some(Duration::from_millis(100)));
}

/// #300 criterion 3 (b): the complexity window counts. Its points left,
/// read as requests at [`COMPLEXITY_POINTS_PER_REQUEST`] each, set the
/// pause when they run out sooner than the requests window.
#[test]
fn pace_delay_takes_a_tighter_complexity_window() {
    // Requests: 3,600 s / 5,000 slots = 720 ms. Complexity: 59,400 points
    // = 99 requests at 600 points, so 3,600 s / 100 slots = 36 s.
    let h = headers(&[
        ("X-RateLimit-Requests-Remaining", "4999"),
        ("X-RateLimit-Requests-Reset", &at(3_600_000)),
        ("X-RateLimit-Complexity-Remaining", "59400"),
        ("X-RateLimit-Complexity-Reset", &at(3_600_000)),
    ]);
    assert_eq!(COMPLEXITY_POINTS_PER_REQUEST, 600);
    assert_eq!(pace_delay(&h, NOW_MS), Some(Duration::from_secs(36)));
}

/// #300 criterion 3 (c): the run-wide pacing budget clamps the pause that
/// crosses it, then grants no more, and says so once at warn.
#[test]
#[tracing_test::traced_test]
fn the_run_wide_pace_budget_stops_further_pauses() {
    let budget = PaceBudget::new(Duration::from_secs(10));
    let low = headers(&[
        ("X-RateLimit-Requests-Remaining", "0"),
        ("X-RateLimit-Requests-Reset", &at(6_000)),
    ]);
    assert_eq!(
        next_pause(&low, NOW_MS, &budget),
        Some(Duration::from_secs(6))
    );
    assert_eq!(
        next_pause(&low, NOW_MS, &budget),
        Some(Duration::from_secs(4)),
        "the pause that crosses the cap is clamped to what is left"
    );
    assert_eq!(next_pause(&low, NOW_MS, &budget), None);
    assert_eq!(next_pause(&low, NOW_MS, &budget), None);
    logs_assert(|lines: &[&str]| {
        match lines
            .iter()
            .filter(|l| l.contains("pacing budget spent"))
            .count()
        {
            1 => Ok(()),
            n => Err(format!("expected one budget-spent line, got {n}")),
        }
    });
    assert_eq!(MAX_TOTAL_PACE, Duration::from_secs(3600));
}

/// #300 criterion 3 (d): no rate-limit headers means no pause, and nothing
/// is charged to the run-wide pacing budget.
#[test]
fn no_rate_limit_headers_means_no_pause_and_no_budget_spent() {
    let budget = PaceBudget::new(Duration::from_secs(1));
    assert_eq!(next_pause(&HeaderMap::new(), NOW_MS, &budget), None);
    let reset_only = headers(&[("X-RateLimit-Requests-Reset", &at(60_000))]);
    assert_eq!(next_pause(&reset_only, NOW_MS, &budget), None);
    let low = headers(&[
        ("X-RateLimit-Requests-Remaining", "0"),
        ("X-RateLimit-Requests-Reset", &at(60_000)),
    ]);
    assert_eq!(
        next_pause(&low, NOW_MS, &budget),
        Some(Duration::from_secs(1)),
        "the whole budget was still there"
    );
}

/// #300 AC2: the GraphQL code is read from the body; anything that is not a
/// short identifier is not logged verbatim.
#[test]
fn graphql_error_code_reads_only_an_identifier() {
    let body =
        r#"{"errors":[{"message":"Rate limit exceeded","extensions":{"code":"RATELIMITED"}}]}"#;
    assert_eq!(graphql_error_code(body).as_deref(), Some("RATELIMITED"));
    let hostile = format!(r#"{{"errors":[{{"extensions":{{"code":"x {FAKE_API_KEY} y"}}}}]}}"#);
    assert_eq!(
        graphql_error_code(&hostile).as_deref(),
        Some("<unrecognised>")
    );
    assert_eq!(graphql_error_code("<html>busy</html>"), None);
}

/// #300 AC2/AC4: the warn line names the status, every rate-limit header
/// value, the GraphQL code and the computed wait, and never the API key,
/// even when the key sits in the header map it reads from.
#[test]
#[tracing_test::traced_test]
fn throttle_log_records_the_header_values_and_never_the_key() {
    let reset = at(90_000);
    let h = headers(&[
        ("Authorization", FAKE_API_KEY),
        ("X-Echo", FAKE_API_KEY),
        ("Retry-After", "17"),
        ("X-RateLimit-Requests-Remaining", "0"),
        ("X-RateLimit-Requests-Reset", &reset),
        ("X-RateLimit-Complexity-Remaining", "900"),
        ("X-RateLimit-Complexity-Reset", "1800000600000"),
    ]);
    let snapshot = RateLimitSnapshot::from_headers(&h);
    log_throttle(
        429,
        &snapshot,
        Some("RATELIMITED"),
        throttle_wait(&h, NOW_MS),
    );

    for needle in [
        "status=429",
        "retry_after=17",
        "requests_remaining=0",
        &format!("requests_reset={reset}"),
        "complexity_remaining=900",
        "complexity_reset=1800000600000",
        "graphql_code=RATELIMITED",
        "wait_ms=17000",
    ] {
        assert!(logs_contain(needle), "log line lacks `{needle}`");
    }
    assert!(!logs_contain(FAKE_API_KEY), "the API key reached the log");
    assert!(
        !logs_contain(&FAKE_API_KEY[..16]),
        "a key prefix reached the log"
    );
}

/// Fail-Open check: a 429 that outlives the retry policy is an error, never
/// an empty success.
#[tokio::test]
async fn a_429_past_the_retry_policy_is_an_error() {
    let policy = RetryPolicy {
        max_attempts: 3,
        base_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(1),
        max_total_delay: Duration::from_millis(100),
    };
    let budget = RetryBudget::new(&policy);
    let h = headers(&[("Retry-After", "0")]);
    let mut calls = 0usize;
    let result: crate::collect::errors::Result<()> =
        with_retry("linear test", &policy, &budget, || {
            calls += 1;
            let err = throttled_error(429, &h, "", NOW_MS);
            async move { Err(err) }
        })
        .await;
    assert!(
        matches!(result, Err(CollectError::Throttled { status: 429, .. })),
        "{result:?}"
    );
    assert_eq!(calls, 3, "every attempt was spent");
}

/// Cap, end to end: a reset an hour away still ends inside the run-wide
/// retry budget, as an error.
#[tokio::test]
async fn a_far_reset_is_bounded_by_the_retry_budget_and_fails() {
    let policy = RetryPolicy {
        max_attempts: 4,
        base_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(1),
        max_total_delay: Duration::from_millis(50),
    };
    let budget = RetryBudget::new(&policy);
    let h = headers(&[
        ("X-RateLimit-Requests-Remaining", "0"),
        ("X-RateLimit-Requests-Reset", &at(3_000_000)),
    ]);
    let started = std::time::Instant::now();
    let result: crate::collect::errors::Result<()> =
        with_retry("linear test", &policy, &budget, || {
            let err = throttled_error(429, &h, "", NOW_MS);
            async move { Err(err) }
        })
        .await;
    assert!(
        matches!(
            result,
            Err(CollectError::Throttled {
                status: 429,
                retry_after: Some(d),
            }) if d == Duration::from_secs(3_000)
        ),
        "{result:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
}
