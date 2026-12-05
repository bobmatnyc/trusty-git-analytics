//! Tests for [`super::FetchFaults`] (#146, #314).
//!
//! Why: #314 makes a reviewer-fetch HTTP 403 non-fatal while every other
//! non-404 status stays fatal, and the PR-list pass keeps its #146 rule. A
//! fail-open change needs each fatal arm pinned, not only the demoted one.
//! What: pure tests on the tally — no HTTP, no database.
//! Test: this module.

use super::{FaultWording, FetchFaults};
use crate::collect::{CollectionFault, FaultSeverity};
use crate::core::db::ReviewerFaultCounts;

const WORDING: FaultWording<'static> = FaultWording {
    label: "github reviewers",
    noun: "pull request(s)",
    fetch: "reviewer fetch",
    lost: "got no reviewer rows",
};

fn of(faults: &[CollectionFault], severity: FaultSeverity) -> Vec<&CollectionFault> {
    faults.iter().filter(|f| f.severity == severity).collect()
}

/// Why: #314 — a reviewer 403 (token scope / SAML SSO) failed every
/// unattended `tga collect`; the owner ruled it non-fatal but named.
/// What: two 403s on the reviewer tally. Asserts no stage failure and one
/// warning that names both PRs, the status and the re-selection.
/// Test: this test. On the pre-#314 rule the 403s are one `StageFailed`.
#[test]
fn a_reviewer_403_is_a_warning_naming_the_prs_not_a_stage_failure() {
    let mut faults = FetchFaults::with_nonfatal_403();
    faults.record("acme/widgets#7".into(), Some(403));
    faults.record("acme/widgets#2".into(), Some(403));
    let out = faults.into_faults(&WORDING, 5);

    assert!(
        of(&out, FaultSeverity::StageFailed).is_empty(),
        "a reviewer 403 must not fail the stage: {out:?}"
    );
    let warnings = of(&out, FaultSeverity::ItemSkipped);
    assert_eq!(warnings.len(), 1, "one warning for the 403s: {out:?}");
    let msg = &warnings[0].message;
    for needle in [
        "2 of 5",
        "HTTP 403",
        "acme/widgets#2, acme/widgets#7",
        "selects them again",
    ] {
        assert!(msg.contains(needle), "missing `{needle}` in: {msg}");
    }
}

/// Why: #314 AC2 — only 403 is demoted. 5xx, 401, 410, a status-less
/// failure and every other non-404 status stay fatal; 404 stays a warning.
/// What: one reviewer tally per status. Asserts exactly one `StageFailed`
/// for each fatal status and exactly one `ItemSkipped` for 404.
/// Test: this test. Catches a demotion that widens past 403.
#[test]
fn every_other_reviewer_failure_keeps_its_pre_314_severity() {
    let fatal: [Option<u16>; 8] = [
        Some(500),
        Some(502),
        Some(503),
        Some(401),
        Some(410),
        Some(400),
        Some(422),
        None,
    ];
    for status in fatal {
        let mut faults = FetchFaults::with_nonfatal_403();
        faults.record("acme/widgets#1".into(), status);
        let out = faults.into_faults(&WORDING, 1);
        assert_eq!(
            of(&out, FaultSeverity::StageFailed).len(),
            1,
            "{status:?} must still fail the reviewer stage: {out:?}"
        );
        assert!(
            of(&out, FaultSeverity::ItemSkipped).is_empty(),
            "{status:?} must not also warn: {out:?}"
        );
    }

    let mut faults = FetchFaults::with_nonfatal_403();
    faults.record("acme/gone#3".into(), Some(404));
    let out = faults.into_faults(&WORDING, 1);
    assert!(of(&out, FaultSeverity::StageFailed).is_empty(), "{out:?}");
    assert_eq!(of(&out, FaultSeverity::ItemSkipped).len(), 1, "{out:?}");
}

/// Why: #314 scopes the demotion to the reviewer pass; the PR-list pass
/// (`GitHubClient`) keeps #146's rule that a 403 fails the stage.
/// What: the default tally records one 403. Asserts one `StageFailed`.
/// Test: this test.
#[test]
fn the_pr_list_tally_still_fails_the_stage_on_403() {
    let mut faults = FetchFaults::default();
    faults.record("acme/widgets".into(), Some(403));
    let out = faults.into_faults(&WORDING, 1);
    assert_eq!(of(&out, FaultSeverity::StageFailed).len(), 1, "{out:?}");
    assert!(of(&out, FaultSeverity::ItemSkipped).is_empty(), "{out:?}");
}

/// Why: #314 AC3 — `failed_other` counts every non-403/non-404 failure,
/// including one with no HTTP status.
/// What: records 403 x2, 404 x1, 500, 401 and a status-less failure.
/// Asserts the counts 2 / 1 / 3. An empty tally counts 0 / 0 / 0.
/// Test: this test.
#[test]
fn counts_split_403_404_and_everything_else() {
    let mut faults = FetchFaults::with_nonfatal_403();
    for (item, status) in [
        ("a/b#1", Some(403)),
        ("a/b#2", Some(403)),
        ("a/b#3", Some(404)),
        ("a/b#4", Some(500)),
        ("a/b#5", Some(401)),
        ("a/b#6", None),
    ] {
        faults.record(item.into(), status);
    }
    assert_eq!(
        faults.counts(),
        ReviewerFaultCounts {
            failed_403: 2,
            failed_404: 1,
            failed_other: 3,
        }
    );
    assert_eq!(
        FetchFaults::with_nonfatal_403().counts(),
        ReviewerFaultCounts::default()
    );
}
