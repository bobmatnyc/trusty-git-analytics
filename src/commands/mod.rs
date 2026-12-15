//! Subcommand implementations for the `tga` binary.
//!
//! Each module exposes a single `run` function invoked by `main.rs` after
//! the CLI is parsed and the database is opened.

pub mod aliases;
pub mod analyze;
pub mod args;
pub mod audit;
pub mod author;
pub mod backfill;
pub mod classify;
pub mod collect;
// #272: the correlation pass as a headless verb.
pub mod correlate;
pub mod date_range;
pub mod deployments;
pub mod dora;
// #111: classifier precision harness.
pub mod eval;
pub mod incidents;
// #5218: read-only database inspection and the data-handling attestation.
pub mod inspect;
pub mod install;
// #5216: the non-interactive install path and the config emission both front
// ends share, split out to keep `install.rs` under the SLOC cap.
pub(crate) mod install_flags;
pub mod install_plan;
pub mod jira;
pub mod linear;
pub mod override_cmd;
// #329: per-PR commit lists from local git refs.
pub mod pr_commits;
pub mod pr_metrics;
pub mod profile;
pub mod report;
pub mod rules;
pub mod tui;
