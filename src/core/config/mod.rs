//! Configuration types deserialized from YAML.
//!
//! The full configuration schema is documented in
//! `docs/trusty-git-analytics/requirements/configuration.md`. This module implements the practical
//! subset needed by the pipeline; unknown YAML keys are ignored (forward
//! compatible) so newer config files can be loaded by older binaries without
//! a hard failure.
//!
//! Paths support tilde-expansion (`~`, `~/foo`) via [`expand_path`].
//!
//! Every config struct and enum here is `#[non_exhaustive]` (#137), so a new
//! key is an additive change. Outside this crate a struct literal (even with
//! `..Default::default()`) does not compile: start from `Default::default()`
//! and assign the public fields, or deserialize the YAML. `GithubConfig`,
//! `JiraConfig` and `LinearConfig` have a `Default` that differs from their
//! YAML defaults; each one's doc names the fields.
//!
//! # Example
//!
//! `no_run`: type-checks the real API without requiring a `config.yaml` on
//! disk at doctest time. // #5460: was `ignore`, which `--include-ignored`
//! forces to run and panics on the missing file
//! ```no_run
//! use std::path::Path;
//! use tga::core::config::Config;
//!
//! let cfg = Config::load(Path::new("config.yaml")).expect("load");
//! println!("repos: {}", cfg.repositories.len());
//! ```

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

use crate::classify::taxonomy::SubcategoryDef;
use crate::core::errors::{Result, TgaError};

pub mod aliases;
pub mod azdo;
// #111: the two-level bucket map, `classification.buckets`.
mod buckets;
// #5770: hand-written `Debug` for every config section holding a credential.
mod credential_debug;
// #5775: hand-written `Serialize` for the same sections — the derived one wrote
// the same credentials to disk rather than to a log.
mod credential_serialize;
pub mod database_path;
// #190: the `linear.stats` block.
mod linear_stats;
// #131: the `llm:` section and the LLM-tier routing enums.
mod llm;
// #252: the opt-in `notion:` block.
mod notion;
// #111: anchor a config's relative paths to its own directory.
mod relative_paths;
// #167: the `classification.repo_map` block (floor mode).
mod repo_map;
pub mod validator;

pub use aliases::{AliasFile, DeveloperAliasEntry};
pub use azdo::AzureDevOpsConfig;
pub use buckets::{
    Bucket, BucketMap, BucketSource, DEFAULT_BUCKETS, MAP_ONLY_CATEGORIES, NO_BUCKET_LABELS,
};
pub use linear_stats::LinearStatsConfig;
pub use llm::{
    // #178: the per-source input budget defaults and the load-time floor.
    default_max_input_tokens_for,
    JevOptions,
    LlmConfig,
    LlmContextItem,
    LlmEffort,
    LlmFallbackScope,
    LlmSource,
    JEV_API_KEY_ENV,
    JEV_DEFAULT_BUDGET_USD,
    JEV_DEFAULT_NAME_MATCHER_BYTES,
    LLM_CLAUDE_DEFAULT_MAX_INPUT_TOKENS,
    LLM_CONTEXT_DEFAULT_MAX_PATHS,
    LLM_CONTEXT_DEFAULT_MAX_PATH_BYTES,
    LLM_DEFAULT_MAX_INPUT_TOKENS,
    LLM_MIN_INPUT_ROOM_TOKENS,
    LLM_MIN_MAX_INPUT_TOKENS,
};
pub use notion::{NotionConfig, NOTION_DEFAULT_LOOKBACK_MINUTES, NOTION_DEFAULT_WORKSPACE};
pub use repo_map::{
    RepoMapConfig, RepoMapMode, REPO_MAP_DEFAULT_EXCEPTIONS, REPO_MAP_DEFAULT_MIN_CONFIDENCE,
};
pub use validator::{ConfigError, ConfigValidator};

/// Top-level configuration root.
///
/// Mirrors the YAML schema from the Python predecessor. All top-level
/// sections are optional except `repositories`, which must contain at
/// least one entry to be useful.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Config {
    /// Repositories to analyze.
    #[serde(default)]
    pub repositories: Vec<RepositoryConfig>,

    /// Team / member roster and aliases.
    #[serde(default)]
    pub team: Option<TeamConfig>,

    /// Output destination and format flags.
    #[serde(default)]
    pub output: Option<OutputConfig>,

    /// Classification cascade settings.
    #[serde(default)]
    pub classification: Option<ClassificationConfig>,

    /// GitHub API credentials and scope.
    #[serde(default)]
    pub github: Option<GithubConfig>,

    /// Bitbucket Cloud API credentials and scope.
    #[serde(default)]
    pub bitbucket: Option<BitbucketConfig>,

    /// JIRA API credentials and scope.
    #[serde(default)]
    pub jira: Option<JiraConfig>,

    /// Linear integration settings.
    #[serde(default)]
    pub linear: Option<LinearConfig>,

    /// Notion activity signal (#252). Opt-in: absent, collect makes no
    /// Notion request. See [`NotionConfig`].
    #[serde(default)]
    pub notion: Option<NotionConfig>,

    /// Project management integrations. Canonical location for ADO,
    /// and future PM tools.
    #[serde(default)]
    pub pm: Option<PmConfig>,

    /// DORA-metrics configuration: deployment ingestion sources, failure
    /// signals for change-failure-rate detection, and incident ingestion.
    /// See [`DoraConfig`].
    #[serde(default)]
    pub dora: Option<DoraConfig>,

    /// Tag and release-branch reachability scanner settings (issue #279).
    ///
    /// Controls whether `tga collect` populates the `on_any_tag`,
    /// `reachable_from_tags`, `on_release_branch`, and `release_branches`
    /// columns of `fact_commit_reachability`. When absent, defaults to
    /// tracking both tags and release branches with the standard patterns.
    #[serde(default)]
    pub reachability: ReachabilityConfig,

    /// Schema version string (e.g. `"1.0"`).
    ///
    /// Stored for forward compatibility with the Python predecessor's YAML
    /// format. Not enforced by the Rust loader — present so files written
    /// for the Python tool deserialize cleanly.
    #[serde(default)]
    pub version: Option<String>,

    /// Named profile (e.g. `"balanced"`).
    ///
    /// Stored for forward compatibility with the Python predecessor. Not
    /// currently consumed by the Rust pipeline.
    #[serde(default)]
    pub profile: Option<String>,

    /// Python-compatible flat alias map: canonical name → list of email
    /// addresses or login aliases.
    ///
    /// When non-empty, takes precedence over [`TeamConfig::members`] for
    /// identity resolution (see [`Config::resolved_aliases`]).
    #[serde(default)]
    pub developer_aliases: HashMap<String, Vec<String>>,

    /// Path to an external aliases file (YAML). If set, entries are merged
    /// with any inline [`Config::developer_aliases`]. The external file takes
    /// precedence for entries with the same canonical name.
    ///
    /// Supports `~` home-directory expansion. Relative paths are resolved
    /// against the directory of the loaded config file when known (passed
    /// to [`Config::resolved_alias_map`]) and otherwise against the current
    /// working directory.
    #[serde(default)]
    pub aliases_file: Option<String>,

    /// Explicit control over the Tier-3/4 fuzzy identity fallback (issue #4251).
    ///
    /// Why: the Jaro-Winkler fallback in
    /// [`crate::collect::identity::resolver::IdentityResolver::resolve`] exists
    /// to guess identities a project has *not* declared. Once a project supplies
    /// a comprehensive [`Self::aliases_file`], every extra roster entry enlarges
    /// the fuzzy haystack and the guesser starts producing cross-identity false
    /// positives (`Crispian Alvarenga` → `Crisandra Fonseca`). A fallback must
    /// not fire when the authoritative answer is already on file.
    /// What: `None` (the default) means "enable the fallback only when no
    /// `aliases_file` is configured". `Some(true)` forces it on even with an
    /// alias file; `Some(false)` forces it off even without one.
    /// Test: see `resolver_tests::aliases_file_disables_tier34_name_fuzzy` and
    /// `resolver_tests::explicit_opt_in_reenables_fuzzy_with_aliases_file`.
    #[serde(default)]
    pub fuzzy_identity_fallback: Option<bool>,

    /// Analysis settings (ML categorization, etc.).
    ///
    /// Parsed for forward compatibility; individual sub-features gate their
    /// own behavior on its presence.
    #[serde(default)]
    pub analysis: Option<AnalysisConfig>,

    /// Cache directory and related settings.
    #[serde(default)]
    pub cache: Option<CacheConfig>,

    /// SQLite database path override.
    ///
    /// Why: setting the database path in YAML lets teams commit a shared
    /// config that points to a team-shared DB location without every operator
    /// having to remember a `--database` flag.
    /// What: when set, the pipeline uses this path as the DB location. The
    /// `--database` CLI flag takes precedence over this value; the hardcoded
    /// default (`tga.db`) is used only when neither is supplied.
    /// Supports `~` home-directory expansion (same as other path fields).
    /// Test: see `config_database_field_parsed` in the unit tests below.
    #[serde(default)]
    pub database: Option<PathBuf>,

    /// Top-level LLM configuration section.
    ///
    /// Why: separates LLM transport concerns (provider, credentials,
    /// region/model) from classification tuning (when to invoke the LLM,
    /// thresholds). When present, this section takes precedence over the
    /// legacy `classification.openrouter_api_key` / `classification.llm_provider`
    /// fields. When absent the pipeline falls back to those fields with a
    /// deprecation warning.
    /// What: holds [`LlmConfig`] deserialized from the `llm:` YAML key.
    /// Test: see `llm_config_parses_from_yaml` in the unit tests below.
    #[serde(default)]
    pub llm: Option<LlmConfig>,

    /// `tga audit` settings (`audit:` in YAML).
    ///
    /// Why (#5482): the audit window was reachable only through `tga audit
    /// --weeks`, and `trusty-audit` spawns `tga audit` with no such flag — so
    /// an engagement could not state its own lookback and every run collected
    /// unbounded history. A config section is what a generated engagement
    /// config can carry.
    /// What: holds [`AuditConfig`]. Absent means "take every default".
    /// Test: `tests::audit_window_weeks_*`.
    #[serde(default)]
    pub audit: Option<AuditConfig>,

    /// Filesystem path to the loaded config file, if any.
    ///
    /// Populated by [`Config::load`] and used to resolve relative paths
    /// (notably [`Config::aliases_file`]). Not serialized to YAML.
    #[serde(skip)]
    pub source_path: Option<PathBuf>,
}

/// The lookback window `tga audit` uses when nothing else names one.
///
/// Why (#5482): one year, per the owner's stated default. It lives here rather
/// than at the sweep's call site so the config accessor and the docs quote the
/// same number.
/// What: `52` ISO weeks.
/// Test: `tests::audit_window_weeks_defaults_when_the_section_is_absent`.
pub const DEFAULT_AUDIT_WINDOW_WEEKS: u32 = 52;

/// `tga audit` configuration (`audit:` in YAML).
///
/// Why (#5482): see [`Config::audit`].
/// What: the audit-specific settings an engagement config declares. Today that
/// is the collection window alone.
/// Test: `tests::audit_window_weeks_reads_the_config_value`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AuditConfig {
    /// Limit the audit's collection and PR metrics to the last N ISO weeks.
    ///
    /// Absent means [`DEFAULT_AUDIT_WINDOW_WEEKS`]. `tga audit --weeks` still
    /// overrides whatever is set here.
    #[serde(default)]
    pub window_weeks: Option<u32>,
}

/// Analysis pipeline configuration (forward-compat with Python schema).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AnalysisConfig {
    /// ML-based commit categorization settings.
    #[serde(default)]
    pub ml_categorization: Option<MlCategorizationConfig>,
}

/// ML categorization toggle and model selection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct MlCategorizationConfig {
    /// Whether ML categorization is enabled.
    #[serde(default)]
    pub enabled: bool,

    /// Optional model identifier.
    #[serde(default)]
    pub model: Option<String>,
}

/// Cache layer configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CacheConfig {
    /// Filesystem directory used for cached artifacts. Supports `~` expansion.
    #[serde(default)]
    pub directory: Option<PathBuf>,
}

/// A single repository to collect commits from.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RepositoryConfig {
    /// Local filesystem path to the repository (supports `~` expansion).
    pub path: PathBuf,

    /// Display name used in reports. Falls back to the directory basename.
    #[serde(default)]
    pub name: Option<String>,

    /// Branch override; if `None`, the default branch is auto-detected.
    #[serde(default)]
    pub branch: Option<String>,

    /// Inclusive start date for commit collection (ISO 8601).
    #[serde(default)]
    pub since_date: Option<String>,

    /// Inclusive end date for commit collection (ISO 8601).
    #[serde(default)]
    pub until_date: Option<String>,

    /// Optional GitHub organization / owner for this repository.
    ///
    /// When set, this is used by the GitHub PR fetcher to construct the
    /// `owner/name` slug for org-wide / multi-repo collection without
    /// requiring `github.repo` to be set. Accepts the alias `owner:` in YAML
    /// for human readability (`org` is canonical to match the existing
    /// `github.org` convention).
    #[serde(default, alias = "owner")]
    pub org: Option<String>,

    /// Explicit GitHub `owner/name` for this repository's API calls.
    ///
    /// #266: overrides the `origin` remote and `org` + `name`, for clones
    /// whose label differs from their GitHub repo (`duetto-repos` lives at
    /// `duettoresearch/duetto`). Same key as gitflow-analytics' YAML.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_repo: Option<String>,

    /// Per-repo opt-out of all-branch walking.
    ///
    /// Why: the 2.0.0 default changed to walk all local branches and remote
    /// tracking refs (`refs/heads/*` + `refs/remotes/origin/*`).  Setting
    /// `head_only: true` restores the legacy HEAD-only walk for a specific
    /// repository while keeping all-branch coverage for every other repo.
    /// Global opt-out is available via the `--head-only` CLI flag on
    /// `tga collect`.
    /// What: when `true`, the `GitCollector` seeds the revwalk from HEAD only
    /// (same behaviour as tga ≤ 1.5.4).  When `false` (the default), all
    /// local heads and `refs/remotes/origin/*` are pushed.
    /// Test: see `tests::multi_branch_coverage` and related in
    /// `collect::git::extractor`.
    #[serde(default)]
    pub head_only: bool,

    /// Optional timeout (in seconds) for the pre-walk `git fetch origin`.
    ///
    /// Why: a single slow or unresponsive remote can stall an entire
    /// `tga collect` run when the default system timeout is very long.
    /// Providing a per-repo cap lets one repo time out without blocking others.
    /// What: when `Some(n)`, the fetch is limited to `n` seconds; when `None`
    /// (the default), the system / git2 transport defaults are used.
    /// Test: exercised indirectly by end-to-end tests that pass `no_fetch=true`.
    #[serde(default)]
    pub fetch_timeout_secs: Option<u64>,

    /// Retries after the first pre-walk `git fetch` attempt (#262).
    ///
    /// Only a transient connect failure (timeout, refused, reset) is retried.
    /// `None` means the default of 2 (3 attempts); `0` disables retries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetch_retries: Option<u32>,

    /// Backoff before the first fetch retry, in seconds (#262).
    ///
    /// Doubles per retry, capped at 30 s, plus up to 25% jitter. `None`
    /// means the default of 2 s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetch_retry_base_secs: Option<u64>,
}

impl RepositoryConfig {
    /// A repository at `path` with every other key at its YAML default.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            ..Self::default()
        }
    }
}

/// Split a GitHub `owner/name` slug into its two parts.
///
/// Why (#266): config load and the collector's `parse_slug` must accept the
/// same slugs, so the rule lives once, in `core`.
/// What: splits at the first `/`; `None` when there is no `/` or either
/// part is empty.
/// Test: `repo_resolver_tests::load_rejects_malformed_github_repo`.
pub fn split_github_slug(slug: &str) -> Option<(&str, &str)> {
    let (owner, repo) = slug.split_once('/')?;
    (!owner.is_empty() && !repo.is_empty()).then_some((owner, repo))
}

/// Team roster and identity aliases.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TeamConfig {
    /// Canonical team members.
    #[serde(default)]
    pub members: Vec<TeamMember>,

    /// Free-form aliases map: alias → canonical name.
    #[serde(default)]
    pub aliases: HashMap<String, String>,

    /// Preferred email domain when selecting the canonical email for a
    /// newly-discovered identity (issue #349).
    ///
    /// Why: by default `tga collect` records the first-seen `author_email`
    /// as the canonical identity. For organisations where most people commit
    /// under multiple email domains (work / personal / GitHub noreply), this
    /// produces inconsistent canonical addresses. Setting `canonical_domain`
    /// prefers any email whose domain matches over a first-seen non-matching
    /// address.
    /// What: when set, the resolver prefers an email whose domain equals this
    /// value (case-insensitive) over the raw observed email, falling back to
    /// the raw value if no domain-matching candidate is available.
    /// Test: see `collect::identity::resolver::tests::canonical_domain_preferred`.
    #[serde(default)]
    pub canonical_domain: Option<String>,
}

/// A canonical team member with optional alias list.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TeamMember {
    /// Canonical display name.
    pub name: String,

    /// Primary email address (canonical).
    pub email: String,

    /// Alternative names/emails that map to this member.
    #[serde(default)]
    pub aliases: Vec<String>,
}

impl TeamMember {
    /// A member `name` with primary `email` and no aliases.
    ///
    /// #137: prefer this to `TeamMember::default()`, whose empty `email` makes
    /// two members collide on `authors.canonical_email` (#2244).
    pub fn new(name: impl Into<String>, email: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            email: email.into(),
            aliases: Vec::new(),
        }
    }
}

/// Build the alias list consumed by `IdentityResolver::from_alias_map` for
/// a single [`TeamMember`], seeding the member's primary `email` as the
/// first entry.
///
/// Why: without this, a team member declared with no `aliases:` sub-list
/// produces an empty alias vec downstream. `IdentityResolver::from_alias_map`
/// derives `canon_email` as "the first alias-list entry containing `@`",
/// which is the empty string for such a member. Because
/// `authors.canonical_email` carries a UNIQUE constraint, two or more
/// non-aliased members collide on the same empty `canonical_email` row
/// (issue #2244). This mirrors [`AliasFile::to_alias_map`]'s
/// `primary_email`-seeding behavior so the `team.members` and
/// `aliases_file` config paths derive `canon_email` consistently.
/// What: prepends `member.email` (when non-empty) to `member.aliases`,
/// then dedupes case-insensitively while preserving order.
/// Test: see `resolved_aliases_seeds_primary_email_for_non_aliased_members`
/// in this module's `tests` block.
fn team_member_alias_list(member: &TeamMember) -> Vec<String> {
    let mut combined: Vec<String> = Vec::with_capacity(member.aliases.len() + 1);
    if !member.email.is_empty() {
        combined.push(member.email.clone());
    }
    combined.extend(member.aliases.iter().cloned());
    // Dedupe while preserving order (mirrors `AliasFile::to_alias_map`).
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    combined.retain(|s| seen.insert(s.to_lowercase()));
    combined
}

/// Output / reporting configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct OutputConfig {
    /// Single output format identifier (`csv`, `json`, `markdown`).
    ///
    /// Retained for backward compatibility; prefer [`OutputConfig::formats`].
    #[serde(default)]
    pub format: Option<String>,

    /// Destination directory for reports.
    ///
    /// Accepts both `directory` (Python-compat) and `output_path` (legacy
    /// Rust) keys in the YAML.
    #[serde(default, alias = "output_path")]
    pub directory: Option<PathBuf>,

    /// Output format list (e.g. `["csv", "markdown"]`).
    #[serde(default)]
    pub formats: Vec<String>,

    /// Include unclassified commits in output.
    #[serde(default)]
    pub include_unclassified: bool,

    /// Include merge commits in output.
    #[serde(default)]
    pub include_merges: bool,

    /// Include file-level details in output.
    #[serde(default)]
    pub include_files: bool,
}

/// Classification cascade configuration.
///
/// `deny_unknown_fields` closes the class of silent-drop bugs seen in
/// issues #259 and #286. Any YAML key under `classification:` that is not
/// a recognised field is rejected at load time with a clear error message.
// #5770: `Debug` is hand-written in `credential_debug`, not derived — the
// derived one printed `openrouter_api_key` in the clear, and `Config` embeds
// this section while deriving `Debug`.
// #5775: `Serialize` is hand-written in `credential_serialize` for the same
// field, which `Config` likewise wrote out in the clear.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ClassificationConfig {
    /// Supplemental rule files to load and merge in order (#445 batch C).
    ///
    /// Why: operators often want to layer project-specific rules on top of a
    /// shared base file without editing it. Listing multiple files here loads
    /// them in order — later files extend or override earlier ones (same-id
    /// rules from a later file win).
    ///
    /// Accepts either a single path string (backward-compatible alias
    /// `rules_file`) or a YAML list of paths. An absent key yields an empty
    /// vec, meaning no user rules are loaded and the built-in defaults are
    /// used exclusively. A relative path is relative to the config file's
    /// directory (#111), as `database:` is.
    ///
    /// Example (YAML):
    /// ```yaml
    /// classification:
    ///   rules_files:
    ///     - ~/shared/base-rules.yaml
    ///     - ./project-overrides.yaml
    /// ```
    ///
    /// Single-path back-compat (equivalent to the old `rules_file:`):
    /// ```yaml
    /// classification:
    ///   rules_file: ~/my-rules.yaml
    /// ```
    #[serde(
        default,
        alias = "rules_file",
        deserialize_with = "deserialize_rules_files"
    )]
    pub rules_files: Vec<PathBuf>,

    /// Repository → category hard override (#158).
    ///
    /// Why (owner ruling 2026-10-07): some repositories map to one category
    /// for every commit, and no message-based tier can know that.
    /// What: every non-merge commit whose repository is a key gets the
    /// mapped category at confidence 1.0 with method `repo_map`, ahead of
    /// every other tier: the manual override, rules (security fixes
    /// included), external sources and the LLM. A mapped commit is never
    /// sent to the LLM. A merge keeps its existing handling.
    ///
    /// Keys are the repository name tga stores in `commits.repository`
    /// (`repositories[].name`, else the path basename), matched whole and
    /// case-sensitively; a key holding `*` is an error. Each value must be a
    /// category the config knows (matched case-insensitively, stored in the
    /// config's spelling): the rules files' categories under
    /// `extend_defaults: false`, else the taxonomy plus every rule category.
    /// Both checks run when `tga classify` or `tga eval` starts, before any
    /// write. Before #158 this key was a fallback that `tga classify` never
    /// applied.
    ///
    /// Example (YAML):
    /// ```yaml
    /// classification:
    ///   repo_categories:
    ///     mcp-services: internal_tooling
    ///     duetto-playwright-e2e: qa
    /// ```
    /// Test: `classify::pipeline_repo_map_tests`.
    ///
    /// #167: a key may also be `<repo>:<prefix>`, and
    /// [`Self::repo_map`] selects floor mode; see
    /// `docs/requirements/configuration.md`.
    #[serde(default)]
    pub repo_categories: HashMap<String, String>,

    /// How [`Self::repo_categories`] applies (#167): `override` (default,
    /// the #158 behaviour) or `floor`, with the floor's exception categories
    /// and their minimum confidence. See [`RepoMapConfig`].
    #[serde(default)]
    pub repo_map: RepoMapConfig,

    /// Whether to engage the LLM fallback tier; `None` when the key is absent.
    ///
    /// `Some(false)` is a hard off switch: no LLM client is built and no LLM
    /// call is made, whatever the top-level `llm:` section says (#175).
    /// `Some(true)` turns the tier on. `None` leaves it to the `llm:`
    /// section, whose presence turns the tier on. A YAML `null` is an error,
    /// not an absent key. Read through [`Config::llm_tier_enabled`].
    #[serde(default, deserialize_with = "llm::deserialize_use_llm")]
    pub use_llm: Option<bool>,

    /// LLM model identifier (provider-specific).
    #[serde(default)]
    pub llm_model: Option<String>,

    /// LLM provider: `"openrouter"`, `"openai"`, or `"auto"` (default `"auto"`).
    ///
    /// `"auto"` prefers OpenRouter when `OPENROUTER_API_KEY` is set, then
    /// falls back to OpenAI when `OPENAI_API_KEY` is set.
    #[serde(default = "default_llm_provider")]
    pub llm_provider: String,

    /// Optional OpenRouter API key. If unset the environment variable
    /// `OPENROUTER_API_KEY` is consulted.
    #[serde(default)]
    pub openrouter_api_key: Option<String>,

    /// Minimum confidence required to accept a classification.
    #[serde(default = "default_confidence_threshold")]
    pub confidence_threshold: f64,

    /// User-defined subcategories. Each entry must declare a `parent`
    /// top-level category. These extend the built-in subcategory registry;
    /// entries whose `name` matches an existing built-in replace it.
    ///
    /// Example YAML:
    /// ```yaml
    /// classification:
    ///   custom_categories:
    ///     - name: "payments"
    ///       parent: "integrations"
    ///       display_name: "Payments Integration"
    ///     - name: "auth"
    ///       parent: "feature"
    /// ```
    #[serde(default)]
    pub custom_categories: Vec<SubcategoryDef>,

    /// Minimum acceptable classification coverage percentage (0–100).
    ///
    /// After a classification run, the pipeline computes the share of
    /// commits that received a non-null, non-`"uncategorized"` verdict and
    /// emits a `tracing::warn!` if the result falls below this threshold.
    #[serde(default = "default_min_coverage_pct")]
    pub min_coverage_pct: f64,

    /// Confidence threshold at or below which the LLM fallback tier is invoked.
    ///
    /// After tiers 1–3 produce a verdict, the LLM fallback fires for any
    /// commit whose `confidence <= llm_fallback_threshold` (and only when
    /// [`Config::llm_tier_enabled`] is true).
    ///
    /// **Default (1.3.0+): `0.65`** — The weighted-sum tier (Tier 2.5) emits
    /// calibrated verdicts in `[0.55, 0.95]`. The legacy fuzzy tier emits
    /// `0.40` (short-message chore) and `0.60` (bare-ticket feature). With
    /// the 0.65 default, any deterministic verdict below 0.65 routes to the
    /// LLM when `use_llm: true`, which includes the low-confidence fuzzy
    /// outputs as well as low-scoring weighted-sum verdicts.
    ///
    /// **Migration note**: users with `use_llm: false` (the default) see no
    /// behaviour change — the threshold only matters when LLM is enabled.
    /// Users with `use_llm: true` who relied on the 0.0 default to skip the
    /// LLM for fuzzy-tier verdicts should pin `llm_fallback_threshold: 0.0`
    /// explicitly to restore the previous behaviour.
    ///
    /// The legacy catch-all rule emits `confidence = 0.3`, so setting this
    /// to `0.35` still routes those through the LLM. The new default of `0.65`
    /// is a broader net that covers fuzzy-tier verdicts (0.40, 0.60) as well.
    #[serde(default = "default_llm_fallback_threshold")]
    pub llm_fallback_threshold: f64,

    /// Which verdicts the LLM fallback may revisit (#111): `low_confidence`
    /// (default, uses [`Self::llm_fallback_threshold`]) or `unanswered`
    /// (only commits the rules left uncategorized; the threshold is ignored).
    /// Merge commits are never sent to the LLM, under either scope.
    /// See [`LlmFallbackScope`].
    #[serde(default)]
    pub llm_fallback_scope: LlmFallbackScope,

    /// Configuration for the weighted-sum tier (Tier 2.5).
    ///
    /// Tier 2.5 sits between the regex tier (Tier 2) and the fuzzy tier (Tier
    /// 3). It composes five cheap signals — keyword density, ticket-prefix
    /// presence, message-length bucket, merge indicator, and file-path bucket
    /// — into per-category scores and emits a calibrated verdict when the
    /// argmax exceeds `min_confidence` (default 0.55).
    ///
    /// Set `weighted_sum.enabled: false` to disable the tier entirely and
    /// restore pre-1.3.0 behaviour (regex falls directly to fuzzy).
    /// The tier votes among built-in category names (`feature`, `bugfix`,
    /// `chore`, `integration`, `platform`, `docs`, `refactor`, `merge`).
    /// #131: when the rules files define the whole category set
    /// (`extend_defaults: false`), the tier is off unless
    /// `weighted_sum.enabled: true` is set; see
    /// `docs/requirements/classification.md`.
    /// #165: an opted-in tier under `extend_defaults: false` answers only
    /// inside that set, the rule categories plus any `categories:` entries,
    /// the set the LLM tier is restricted to. A verdict whose category is
    /// outside it is dropped and the commit falls through to the next tier;
    /// one inside it is kept in the set's spelling. This holds with or
    /// without a `categories:` list.
    #[serde(default)]
    pub weighted_sum: crate::classify::tiers::weighted_sum::WeightedSumConfig,

    /// Maximum number of concurrent in-flight LLM fallback requests.
    ///
    /// The LLM fallback tier issues one HTTP request per commit whose
    /// confidence is at or below [`Self::llm_fallback_threshold`]. Issuing
    /// these serially yields ~1 second per commit, which is intolerable on
    /// large corpora (e.g. 1000+ commits → 15+ minutes). Running them through
    /// `buffer_unordered(llm_fallback_concurrency)` typically cuts wall-clock
    /// time by an order of magnitude.
    ///
    /// Defaults to `8`. Increase for higher-throughput providers; decrease if
    /// you hit upstream rate limits.
    #[serde(default = "default_llm_fallback_concurrency")]
    pub llm_fallback_concurrency: usize,

    /// When `true`, all external classification sources (JIRA, GitHub Issues)
    /// are disabled for this run, regardless of `sources:` configuration in
    /// the rules file.
    ///
    /// Set via the `--no-external` CLI flag or in `config.yaml` for permanent
    /// offline / CI mode. Defaults to `false`.
    #[serde(default)]
    pub no_external: bool,

    /// Issue a `PRAGMA wal_checkpoint(PASSIVE)` every N commits during
    /// classification to limit crash-window data loss (issue #298).
    ///
    /// On a 22-minute classify run with no intermediate checkpoints, a crash
    /// can lose all classifications since the last automatic SQLite checkpoint.
    /// Setting this to a positive value periodically flushes the WAL so the
    /// maximum data-loss window is bounded.
    ///
    /// - `0` (default) — no periodic checkpoints (only the on-exit
    ///   `TRUNCATE` checkpoint runs).
    /// - `> 0` — checkpoint every N commits written.
    ///
    /// Recommended for corpora > 5000 commits: set to `5000`.
    /// This field is also accepted at `dora.classify.checkpoint_every` in
    /// the YAML for backward-compat, but `classification.checkpoint_every`
    /// is the canonical location.
    #[serde(default)]
    pub checkpoint_every: usize,

    /// External classification sources to consult before commit-message rules.
    ///
    /// Each entry describes one external system (JIRA or GitHub Issues).
    /// When a commit message contains a ticket key matching the source's
    /// pattern, the source is queried for issue type/labels which are then
    /// used to derive a classification category via the configured mappings.
    ///
    /// Populated from the `sources:` block in the rules YAML or from
    /// `config.yaml`. Ignored when `no_external` is `true`.
    #[serde(default)]
    pub sources: Vec<crate::classify::sources::SourceConfig>,

    /// #111: the two-level map, bucket name → fine categories. Absent means
    /// [`BucketMap::default`]; a present map replaces the default whole.
    /// Read through [`Config::bucket_map`].
    ///
    /// ```yaml
    /// classification:
    ///   buckets:
    ///     Maintenance: [bug_fix, devops, security, qa, upkeep]
    ///     Value Creation: [new_feature, integration, content_design]
    ///     Foundational Investment: [platform_infrastructure, data_science]
    ///     Internal Tooling: [internal_tooling]
    /// ```
    #[serde(default)]
    pub buckets: Option<BucketMap>,
}

/// Deserialize `rules_files` from either a single path string or a list of paths.
///
/// Why: back-compat with the legacy `rules_file: Option<PathBuf>` field.
/// The `#[serde(alias = "rules_file")]` attribute handles the rename; this
/// deserializer handles the scalar-vs-list duality.
/// What: accepts an absent key → `[]`, a single string → `[path]`, or a
/// YAML list → `[path, …]`.
/// Test: `tests::rules_files_single_string_back_compat` and
/// `tests::rules_files_list_parses`.
fn deserialize_rules_files<'de, D>(deserializer: D) -> std::result::Result<Vec<PathBuf>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(PathBuf),
        Many(Vec<PathBuf>),
        Null,
    }
    match OneOrMany::deserialize(deserializer)? {
        OneOrMany::One(p) => Ok(vec![p]),
        OneOrMany::Many(v) => Ok(v),
        OneOrMany::Null => Ok(vec![]),
    }
}

fn default_confidence_threshold() -> f64 {
    0.7
}

fn default_min_coverage_pct() -> f64 {
    20.0
}

fn default_llm_provider() -> String {
    "auto".to_string()
}

fn default_llm_fallback_concurrency() -> usize {
    8
}

/// Default LLM fallback threshold (1.3.0+).
///
/// Why: raised from 0.0 to 0.65 in 1.3.0 so that low-confidence deterministic
/// verdicts (fuzzy tier: 0.40 chore, 0.60 feature; weighted-sum tier: anything
/// below 0.65) automatically route to the LLM when `use_llm: true`. Users with
/// `use_llm: false` see no behaviour change.
/// What: returns the default threshold value of 0.65.
/// Test: see `pipeline_writes_complexity_to_db` (pipeline test) which pins
/// `llm_fallback_threshold: 1.0` explicitly to force LLM routing.
fn default_llm_fallback_threshold() -> f64 {
    0.65
}

impl Default for ClassificationConfig {
    fn default() -> Self {
        Self {
            rules_files: Vec::new(),
            repo_categories: HashMap::new(),
            repo_map: RepoMapConfig::default(),
            use_llm: None,
            llm_model: None,
            llm_provider: default_llm_provider(),
            openrouter_api_key: None,
            confidence_threshold: default_confidence_threshold(),
            custom_categories: Vec::new(),
            min_coverage_pct: default_min_coverage_pct(),
            llm_fallback_threshold: default_llm_fallback_threshold(),
            llm_fallback_scope: LlmFallbackScope::default(),
            llm_fallback_concurrency: default_llm_fallback_concurrency(),
            no_external: false,
            sources: Vec::new(),
            weighted_sum: crate::classify::tiers::weighted_sum::WeightedSumConfig::default(),
            checkpoint_every: 0,
            buckets: None,
        }
    }
}

fn default_true() -> bool {
    true
}

/// Tag and release-branch reachability configuration (issue #279).
///
/// Why: teams using cherry-pick-to-release deployment patterns need to
/// distinguish "deployed via tag" from "abandoned WIP".  This block controls
/// whether and how the reachability scanner runs.
/// What: enables/disables the tag scan, the release-branch scan, and the set
/// of branch-name glob patterns (e.g. `release/*`, `hotfix/*`) to match.
/// Test: loaded from YAML alongside the top-level Config; consumed by
/// `collect::git::reachability::scan_and_persist`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ReachabilityConfig {
    /// If `true`, walk all git tags and populate `on_any_tag` /
    /// `reachable_from_tags`. Defaults to `true`.
    #[serde(default = "default_true")]
    pub track_tags: bool,

    /// If `true`, walk branches matching `release_branch_patterns` and
    /// populate `on_release_branch` / `release_branches`. Defaults to `true`.
    #[serde(default = "default_true")]
    pub track_release_branches: bool,

    /// Glob patterns for branch names treated as release branches.
    /// Supports a single `*` wildcard. Defaults to
    /// `["release/*", "hotfix/*", "chore/release-*", "v*"]`.
    #[serde(default = "default_release_branch_patterns")]
    pub release_branch_patterns: Vec<String>,
}

fn default_release_branch_patterns() -> Vec<String> {
    vec![
        "release/*".to_string(),
        "hotfix/*".to_string(),
        "chore/release-*".to_string(),
        "v*".to_string(),
    ]
}

impl Default for ReachabilityConfig {
    fn default() -> Self {
        Self {
            track_tags: true,
            track_release_branches: true,
            release_branch_patterns: default_release_branch_patterns(),
        }
    }
}

/// Linear project management integration settings.
///
/// `LinearConfig::default()` is NOT an omitted `linear:` block: it gives
/// `fetch_on_reference: false`, where YAML gives `true` (#137). Set that field
/// when building one in code.
// #5770: `Debug` is hand-written in `credential_debug`, not derived — the
// derived one printed `api_key` in the clear.
// #5775: `Serialize` is hand-written in `credential_serialize` for the same
// field.
#[derive(Clone, Default, Deserialize)]
#[non_exhaustive]
pub struct LinearConfig {
    /// Linear API key (personal or workspace).
    ///
    /// Supports `${LINEAR_API_KEY}` env-var substitution.
    #[serde(default)]
    pub api_key: Option<String>,

    /// Only fetch issues from these team keys (e.g. `["ENG", "FE"]`).
    /// Empty = all teams.
    #[serde(default)]
    pub team_keys: Vec<String>,

    /// Fetch issue details when a commit message references a Linear issue ID.
    #[serde(default = "default_true")]
    pub fetch_on_reference: bool,

    /// Optional override regex for detecting Linear ticket references in
    /// commit messages.
    ///
    /// Must contain at least one capture group; capture group 1 is treated
    /// as the ticket ID. When `None`, the default pattern is used:
    /// `\b([A-Z][A-Z0-9]{0,9})-(\d+)\b` (same shape as JIRA keys —
    /// configurable here because Linear team prefixes are user-defined per
    /// workspace, so the default ten-character upper limit can be too
    /// restrictive).
    ///
    /// Validated at config-load time: invalid patterns cause [`Config::load`]
    /// to return an error.
    #[serde(default)]
    pub ticket_regex: Option<String>,

    /// Lower bounds for `tga linear stats` (#190). Absent: no bounds.
    #[serde(default)]
    pub stats: LinearStatsConfig,

    /// Run the bulk Linear sync (issues and reference entities) inside
    /// `tga collect` and `tga analyze`. Scope: every entry in `team_keys`,
    /// or every team the key can see when `team_keys` is empty.
    // #190: opt-in (D8f); off, collect makes no bulk Linear request.
    #[serde(default)]
    pub sync_on_collect: bool,

    /// Expected Linear workspace `urlKey` (e.g. `pace`). When set, every
    /// Linear client first reads `organization { urlKey }` once and refuses
    /// to send any other request if the API key belongs to a different
    /// workspace. Absent: no check, no extra request.
    // #272: workspace guard; additive and optional.
    #[serde(default)]
    pub workspace: Option<String>,

    /// Repositories whose ticket keys resolve against Linear only.
    ///
    /// Each entry matches a repository's label (`name`, else the path
    /// basename) or its owner (`org`, else the owner half of `github_repo`).
    /// A matched repo is skipped by every other PM adapter, so a key such as
    /// `PLA-12` is never looked up in JIRA. Empty: today's behaviour.
    // #272: per-repo PM scope; additive and optional.
    #[serde(default)]
    pub repos: Vec<String>,
}

/// Project management integrations config block.
///
/// Located at `pm:` in YAML (clean namespace, avoids jira/jira_integration
/// dual-stack). Each member is independently optional; presence of the `pm`
/// block does not require any specific integration to be configured.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[non_exhaustive]
pub struct PmConfig {
    /// Azure DevOps integration (Phase 1: config + stub client).
    #[serde(default)]
    pub azure_devops: Option<AzureDevOpsConfig>,
}

/// DORA-metrics configuration (issues #207, #208, #212, #213).
///
/// Why: DORA metrics (deployment frequency, lead time, change failure
/// rate, mean time to recovery) require ingesting deployment events and
/// incidents from external sources and tying them back to commits.
/// What: groups deployment-source selection, failure-signal patterns,
/// and incident-source paths in one block.
/// Test: parsed by the YAML loader; consumed by the
/// `tga deployments collect` and `tga dora` commands.
///
/// `Default` is hand-written rather than derived — see the `impl` below.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DoraConfig {
    /// Source for deployment ingestion.
    ///
    /// One of: `github_releases`, `git_tags`, `github_actions`, `manual`.
    /// Defaults to `git_tags` because it works against any local checkout
    /// without external credentials.
    #[serde(default = "default_deployment_source")]
    pub deployment_source: String,

    /// Regex matching git tags that represent a production deployment.
    /// Default matches semver tags like `v1.2.3`.
    #[serde(default = "default_deployment_tag_pattern")]
    pub deployment_tag_pattern: String,

    /// Default branch that production deployments are cut from.
    #[serde(default = "default_production_branch")]
    pub production_branch: String,

    /// Optional GitHub Actions workflow file name (e.g.
    /// `deploy-production.yml`). Consumed when `deployment_source` is
    /// `github_actions` — currently stubbed; see source for details.
    #[serde(default)]
    pub deployment_workflow: Option<String>,

    /// Failure-signal patterns used by `tga dora` to identify deploys
    /// that were followed by a change-failure-rate event (issue #208).
    #[serde(default)]
    pub failure_signals: Vec<FailureSignal>,

    /// Path to a directory of incident JSON / CSV files (Datadog dump,
    /// etc.) consumed by `tga deployments collect` (issue #213). When
    /// `None`, the Datadog path is skipped and only JIRA SRE-derived
    /// incidents (if configured) populate `fact_incidents`.
    #[serde(default)]
    pub datadog_dir: Option<PathBuf>,
}

/// Why: #5304 — a config with no `dora:` block reached
/// `commands::deployments::run` through `config.dora.unwrap_or_default()`, and
/// the DERIVED `Default` zeroed `deployment_source` to `String::new()`. The
/// `#[serde(default = "…")]` attributes only fire when a `dora:` mapping is
/// actually present, so the two paths disagreed and every unconfigured repo
/// failed with `unknown deployment_source ''`.
/// What: routes each field through the same `default_*` function serde uses, so
/// "no `dora:` key" and "`dora:` with every field omitted" cannot drift apart.
/// Test: `commands::deployments::tests::missing_dora_block_defaults_to_git_tags`,
/// `core::config::tests::dora_default_matches_empty_dora_block`.
impl Default for DoraConfig {
    fn default() -> Self {
        Self {
            deployment_source: default_deployment_source(),
            deployment_tag_pattern: default_deployment_tag_pattern(),
            production_branch: default_production_branch(),
            deployment_workflow: None,
            failure_signals: Vec::new(),
            datadog_dir: None,
        }
    }
}

fn default_deployment_source() -> String {
    "git_tags".to_string()
}

fn default_deployment_tag_pattern() -> String {
    // Matches `v1.2.3`, `v1.2.3-rc.4`, `1.2.3`.
    r"^v?[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9.\-]+)?$".to_string()
}

fn default_production_branch() -> String {
    "main".to_string()
}

/// One failure-signal rule used by `tga dora` to flag a deploy as a
/// change-failure-rate event (issue #208).
///
/// Why: change-failure-rate is "what % of production deploys were
/// followed by a failure event within N hours". The signal can be a
/// classification verdict (`work_type: bug_fix`) or a raw commit-message
/// pattern; either way the operator owns the policy.
/// What: combines a `work_type` predicate, an optional branch filter,
/// an optional regex pattern, and a within-hours window.
/// Test: parsed alongside `DoraConfig` and consumed by
/// `commands::dora`.
///
/// `Default` is hand-written rather than derived — see the `impl` below.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct FailureSignal {
    /// Match classification `category` (case-sensitive). `None` = match
    /// any classification.
    #[serde(default)]
    pub work_type: Option<String>,

    /// Restrict matches to commits on this branch. `None` = no filter.
    #[serde(default)]
    pub on_branch: Option<String>,

    /// Regex over the commit message. `None` = no regex filter.
    /// Validated at load via `Config::validate_dora_signals`.
    #[serde(default)]
    pub commit_message_pattern: Option<String>,

    /// Time window after a deploy in which this signal counts as a
    /// failure. Defaults to 48 hours.
    #[serde(default = "default_failure_window_hours")]
    pub within_hours: u32,
}

/// The value an empty `failure_signals` entry deserializes to.
///
/// Why: a derived `Default` gave `within_hours: 0`, a window that matches no
/// commit, so change-failure-rate read 0% with no error (#137, as #5304 did
/// for [`DoraConfig`]).
/// What: `within_hours` is [`default_failure_window_hours`]; every filter is
/// `None`.
/// Test: `core::config::tests::failure_signal_default_matches_empty_yaml`.
impl Default for FailureSignal {
    fn default() -> Self {
        Self {
            work_type: None,
            on_branch: None,
            commit_message_pattern: None,
            within_hours: default_failure_window_hours(),
        }
    }
}

fn default_failure_window_hours() -> u32 {
    48
}

/// GitHub API integration settings.
///
/// Why: centralises every GitHub-specific knob so YAML authors have a single
/// section to edit and so type-safe validation covers all fields at once.
/// What: deserialized from the `github:` YAML block; used by collection,
/// resolver, and org-discovery paths throughout `tga collect`.
/// Test: `github_config_serde_*` tests in this module; org/reviewer fields
/// tested in `collect::github::org_discovery` and `reviewer_store` tests.
///
/// `#[non_exhaustive]` since #5219, which added `fetch_on_reference`. A config
/// section grows a knob whenever a provider learns an option, and every
/// addition is otherwise a SemVer-major break for a published crate.
///
/// `GithubConfig::default()` is NOT an omitted-keys YAML block (#137): it gives
/// `fetch_on_reference: false`, `fetch_pr_reviews: false` and
/// `review_fetch_concurrency: 0`, where YAML gives `true`, `true` and `1`.
/// It also gives `review_fetch_max_prs: 0` (no cap), where YAML gives `500`
/// (#245). Outside this crate, start from `default()` and set those fields
/// too, or deserialize the section.
// #5770: `Debug` is hand-written in `credential_debug`, not derived — the
// derived one printed `token` in the clear.
// #5775: `Serialize` is hand-written in `credential_serialize` for the same
// field.
#[derive(Clone, Default, Deserialize)]
#[non_exhaustive]
pub struct GithubConfig {
    /// Personal access token (often sourced from `GITHUB_TOKEN`).
    #[serde(default)]
    pub token: Option<String>,

    /// Organization slug for org-wide queries (back-compat singular form).
    ///
    /// This field coexists with [`Self::orgs`]. Both are merged into the
    /// effective org list (deduplicated, `orgs` first) during collection.
    /// Prefer `orgs: [...]` for new configs; keep `org: ...` for unchanged
    /// single-org setups.
    #[serde(default)]
    pub org: Option<String>,

    /// Multi-org list for org-wide PR discovery (issue #742).
    ///
    /// Each entry is an org slug (e.g. `duettoresearch`). When
    /// [`Self::discover_orgs`] is `true`, the collection pipeline calls
    /// `GET /orgs/{org}/repos` for every entry and unions the discovered repos
    /// with those resolved from `repositories[]`. Merged with the singular
    /// `org` field (duplicate-free, `orgs` order preserved) before discovery
    /// runs.
    ///
    /// Leave empty (the default) to keep single-org / per-repo behaviour.
    #[serde(default)]
    pub orgs: Vec<String>,

    /// Whether `collect` discovers every repository in `org` / `orgs` and
    /// fetches PRs for all of them (#188).
    ///
    /// Defaults to `false`: PRs are fetched only for the repositories that
    /// `repo` or `repositories[]` name, and `org` only supplies their owner.
    /// Set `true` for org-wide discovery; archived repositories are skipped.
    #[serde(default)]
    pub discover_orgs: bool,

    /// Single-repository slug (`owner/name`).
    #[serde(default)]
    pub repo: Option<String>,

    /// Whether to fetch pull request metadata.
    #[serde(default)]
    pub fetch_prs: bool,

    /// Whether to fetch PR reviewer data from the GitHub reviews API.
    ///
    /// Defaults to `true` so reviewer data is collected whenever `fetch_prs`
    /// is enabled (matching ADO behaviour). Set to `false` to opt out, e.g.
    /// when rate limits are a concern.
    ///
    /// Reviewer data is fetched serially after PRs are stored. The
    /// concurrency can be tuned via [`Self::review_fetch_concurrency`].
    #[serde(default = "default_fetch_pr_reviews")]
    pub fetch_pr_reviews: bool,

    /// Maximum concurrent requests when fetching PR reviews (default 1).
    ///
    /// Serial fetching (the default) is the safest setting for rate-limit
    /// budgets: each `GET /repos/{o}/{r}/pulls/{n}/reviews` call contributes
    /// to the token's 5 000 req/hour ceiling. Increase carefully — GitHub's
    /// secondary rate limits can throttle concurrent requests even when the
    /// primary hourly bucket is non-zero.
    #[serde(default = "default_review_fetch_concurrency")]
    pub review_fetch_concurrency: u32,

    /// Most pull requests one reviewer pass fetches reviews for (default
    /// 500); `0` means no cap.
    ///
    /// Why: #245 — an unbounded pass over a large history spent the rate
    /// budget on old pull requests and ended INCOMPLETE before newer ones got
    /// reviews. The pass is newest-first, so the cap keeps each run's cost
    /// bounded while the PRs that matter most are read first; the rest stay
    /// selectable and later runs reach them.
    /// What: the `LIMIT` on the reviewer pass's selection of pull requests
    /// never checked, or updated since their last check. Ignored by
    /// `--force-refresh-prs`, which re-reads every GitHub pull request.
    /// Test: `crate::collect::github_pipeline::review_select_tests::selection_is_newest_first_and_capped`.
    // #245: bounds the reviewer pass.
    #[serde(default = "default_review_fetch_max_prs")]
    pub review_fetch_max_prs: u32,

    /// Items between two `collect phase progress` lines in the GitHub PR
    /// fetch (repositories) and the reviewer pass (pull requests); default
    /// 25. `0` turns the count-based lines off; the 60 s heartbeat stays.
    ///
    /// Why: #334 — both phases ran silent for up to 84 minutes, so a slow
    /// weekly could not name its slow step.
    /// What: the `every` argument of
    /// [`crate::collect::phase_progress::PhaseProgress::start`].
    /// Test: `crate::collect::github_pipeline::progress_tests`.
    // #334: progress cadence for the post-walk GitHub phases.
    #[serde(default = "default_progress_log_every")]
    pub progress_log_every: u32,

    /// Optional override regex for detecting GitHub issue / PR references
    /// in commit messages.
    ///
    /// Must contain at least one capture group; capture group 1 is treated
    /// as the ticket reference (e.g. `#42`). When `None`, the default
    /// pattern is used: `(?m)(?:^|\s)(#\d+)\b` — this requires a leading
    /// whitespace or start-of-line to avoid matching hex colors. Override
    /// when you need to detect `Fix:#123`, `(#123)`, `closes#42`, etc.
    ///
    /// Validated at config-load time: invalid patterns cause [`Config::load`]
    /// to return an error.
    #[serde(default)]
    pub ticket_regex: Option<String>,

    /// Whether to fetch the GitHub issues referenced by commit messages and
    /// write them into `work_items`.
    ///
    /// Defaults to `true` (#5219), as all four providers do — Linear and
    /// Azure DevOps already did. Uniformity is the point of routing every
    /// provider through one abstraction, and #5219 was reopened precisely
    /// because `github.ticket_regex` validated cleanly while affecting no
    /// output; a writer that ships off by default reproduces that.
    ///
    /// Known cost, accepted rather than overlooked: an upgrade starts issuing
    /// one issue lookup per detected `#N` on the first `tga collect`, against
    /// the token's hourly budget, for every user who had configured GitHub for
    /// pull requests alone. Set this to `false` to opt out.
    #[serde(default = "default_true")]
    pub fetch_on_reference: bool,

    /// Why this run cannot reach GitHub issues at all, stated by whoever wrote
    /// the config (#6130).
    ///
    /// Why: a caller that knows up front there is no GitHub identity to query —
    /// `trusty-audit` auditing a checkout whose only remote is a filesystem
    /// path, say — had two ways to express that, and both were wrong. Leaving
    /// [`Self::repo`] unset makes
    /// [`build_adapters`](crate::collect::pm_adapter::build_adapters) drop the
    /// adapter behind a `warn!` nobody reads, which is a BLIND gate: the
    /// report's issue-derived sections then read as clean rather than as
    /// unassessed. Inventing a slug is worse — `local/trusty-tools` 404'd 3152
    /// of 3152 lookups, failed the `collect` stage closed, and stopped the
    /// audit before it could package.
    ///
    /// What: a REASON, never a boolean, on the `PREFLIGHT_SEMVER_UNVERIFIED`
    /// model (#5620). Set → the GitHub work-item leg is DECLARED ABSENT: no
    /// adapter is built, the reason is logged, and
    /// [`sweep_gap_lines`](crate::audit::sweep_gap_lines) names it in the
    /// report's Gaps section. Unset → nothing changes, and a `repo` whose fetch
    /// fails still fails the stage closed exactly as before.
    /// Test: `crate::collect::pm_adapter::tests::a_declared_absent_github_leg_builds_no_adapter`,
    /// `crate::audit::tests::a_declared_absent_leg_is_named_in_the_gap_lines`.
    #[serde(default)]
    pub work_items_unavailable: Option<String>,
}

impl GithubConfig {
    /// The reason the GitHub work-item leg was declared absent, if it was.
    ///
    /// The single reader of [`Self::work_items_unavailable`], so "declared
    /// absent" means one thing everywhere: a non-blank reason string. A blank
    /// one declares nothing — an empty string names no gap, and treating it as
    /// a declaration would let a formatting slip silence the leg.
    /// Test: `crate::collect::pm_adapter::tests::a_blank_reason_does_not_declare_the_leg_absent`.
    pub fn work_items_declared_absent(&self) -> Option<&str> {
        self.work_items_unavailable
            .as_deref()
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
    }
}

fn default_fetch_pr_reviews() -> bool {
    true
}

fn default_review_fetch_concurrency() -> u32 {
    1
}

// #245: default cap on one reviewer pass.
fn default_review_fetch_max_prs() -> u32 {
    500
}

// #334: one progress line per 25 repositories or pull requests.
fn default_progress_log_every() -> u32 {
    25
}

/// Bitbucket Cloud API integration settings.
///
/// Auth must be supplied via **either** an access token (Bearer) **or** a
/// `username` + `app_password` pair (Basic auth). The validator enforces
/// "at least one usable mode populated" when `fetch_prs == true` — a wholly
/// auth-less config is rejected, partially-filled Basic auth (username
/// without password, or vice versa) is rejected, but populating both modes
/// at once is *accepted* and resolved by the client via Bearer-wins
/// precedence (token > username+password). This is intentional: it lets
/// operators set both during a migration from App Password to access token
/// without a transient failure window.
///
/// Tokens / passwords may also be sourced from the environment variables
/// `BITBUCKET_TOKEN` and `BITBUCKET_APP_PASSWORD` — the validator treats
/// either source as satisfying the requirement.
// #5770: `Debug` is hand-written in `credential_debug`, not derived — the
// derived one printed `app_password` and `token` in the clear.
// #5775: `Serialize` is hand-written in `credential_serialize` for both fields.
// #5220: `workspaces` is a new pub field, which `constructible_struct_adds_field`
// scores as a break against the published 6.0.0. Every alternative was measured
// and is worse: `#[non_exhaustive]` trades it for `struct_marked_non_exhaustive`,
// and a private field trades it for `constructible_struct_adds_private_field`.
// The crate already owes a major bump for the same lint (#6744, InstallArgs),
// and this field rides that bump rather than causing one.
// #137: `#[non_exhaustive]` now, with every other config section, so the next
// field is additive.
#[derive(Clone, Default, Deserialize)]
#[non_exhaustive]
pub struct BitbucketConfig {
    /// Bitbucket account / workspace member username (required for Basic auth).
    #[serde(default)]
    pub username: Option<String>,

    /// Bitbucket App Password (Basic auth secret).
    ///
    /// Falls back to the `BITBUCKET_APP_PASSWORD` env var when unset.
    #[serde(default)]
    pub app_password: Option<String>,

    /// Workspace / repository access token (Bearer auth).
    ///
    /// Falls back to the `BITBUCKET_TOKEN` env var when unset. If both
    /// `token` and `app_password` are set the token wins.
    #[serde(default)]
    pub token: Option<String>,

    /// Workspace slug, e.g. the `myteam` in
    /// `bitbucket.org/myteam/myrepo`.
    #[serde(default)]
    pub workspace: Option<String>,

    /// Workspace slugs whose repository list is discovered over the API
    /// (#5220), the Bitbucket counterpart of [`GithubConfig::orgs`].
    ///
    /// Why: `workspace` + `repo_slug` names exactly one repository, so a
    /// workspace of 200 repositories had to be transcribed by hand. Naming the
    /// workspace here instead makes `tga` page
    /// `GET /2.0/repositories/{workspace}` and collect from whatever the token
    /// can see.
    /// What: each entry is discovered independently and the results are unioned
    /// with the singular `workspace`/`repo_slug` pair. A workspace listed here
    /// needs no `repo_slug`, and the validator stops demanding one.
    /// [`Self::workspace`] is deliberately NOT treated as a discovery source:
    /// it is half of a repository coordinate, so promoting it would silently
    /// widen every existing single-repository config to the whole workspace.
    /// Test: `effective_workspaces_trims_and_deduplicates`,
    /// `discovered_repos_union_with_the_configured_pair`.
    #[serde(default)]
    pub workspaces: Vec<String>,

    /// Repository slug, e.g. the `myrepo` in
    /// `bitbucket.org/myteam/myrepo`.
    ///
    /// Required when [`Self::workspaces`] is empty; with workspace discovery
    /// configured the repository set comes from the API instead (#5220).
    #[serde(default)]
    pub repo_slug: Option<String>,

    /// Whether to fetch pull request metadata.
    #[serde(default)]
    pub fetch_prs: bool,

    /// Override the Bitbucket API base URL.
    ///
    /// Defaults to `https://api.bitbucket.org/2.0`. This is primarily a
    /// test seam so `wiremock::MockServer::uri()` can stand in for the
    /// real API; production users should not need to set it.
    #[serde(default)]
    pub api_base_url: Option<String>,
}

/// JIRA Cloud / Server integration settings.
///
/// `#[non_exhaustive]` since #5219, which added `fetch_on_reference` — same
/// reasoning as [`GithubConfig`].
///
/// `JiraConfig::default()` is NOT an omitted `jira:` block: it gives
/// `fetch_on_reference: false`, where YAML gives `true` (#137). Set that field
/// when building one in code.
// #5770: `Debug` is hand-written in `credential_debug`, not derived — the
// derived one printed `token` in the clear.
// #5775: `Serialize` is hand-written in `credential_serialize` for the same
// field.
#[derive(Clone, Default, Deserialize)]
#[non_exhaustive]
pub struct JiraConfig {
    /// Base URL of the JIRA instance.
    #[serde(default)]
    pub url: Option<String>,

    /// API username (typically an email address for Cloud).
    #[serde(default)]
    pub username: Option<String>,

    /// API token.
    #[serde(default)]
    pub token: Option<String>,

    /// Project key for filtering issues (e.g. `API`).
    #[serde(default)]
    pub project_key: Option<String>,

    /// IANA timezone in which this JIRA account evaluates JQL date literals
    /// (e.g. `UTC`, `America/New_York`).
    ///
    /// Why this exists: JQL date literals carry no timezone and JIRA resolves
    /// them in the querying account's profile timezone, so `tga jira sync`
    /// must know it to place its `updated >=` window on the right instant.
    /// Leave unset to discover it from `GET /rest/api/3/myself`; set it to
    /// pin the value explicitly (required when the account is
    /// unauthenticated, or when `/myself` is unreachable from the sync host).
    #[serde(default)]
    pub timezone: Option<String>,

    /// Maps JIRA project keys to canonical work types (subcategory names).
    ///
    /// Used by the Tier 1.6
    /// [`crate::classify::tiers::jira_project_tier::JiraProjectTier`]
    /// classifier (issue #206). The tier fires between exact-keyword and
    /// regex matching, so project mappings outrank the generic
    /// `jira-ticket` regex rule but still defer to Tier-0 manual
    /// overrides and exact conventional-commit prefixes.
    ///
    /// Accepts the `jira_project_mapping` (singular) alias for parity
    /// with the issue-#206 spec.
    ///
    /// Example YAML:
    /// ```yaml
    /// jira:
    ///   jira_project_mappings:
    ///     TQL: bug_fix
    ///     APEX: integration
    ///     INFRA: platform_infrastructure
    ///     SEC: security
    /// ```
    #[serde(default, alias = "jira_project_mapping")]
    pub jira_project_mappings: HashMap<String, String>,

    /// Per-verdict confidence emitted by the JIRA project mapping tier.
    ///
    /// Defaults to
    /// [`crate::classify::tiers::jira_project_tier::DEFAULT_PROJECT_MAPPING_CONFIDENCE`]
    /// (0.88). Tune downward to make exact-keyword rules win more often,
    /// upward to crowd out manual overrides less aggressively.
    #[serde(default)]
    pub jira_project_mapping_confidence: Option<f64>,

    /// Optional override regex for detecting JIRA ticket references in
    /// commit messages.
    ///
    /// Must contain at least one capture group; capture group 1 is treated
    /// as the ticket key (e.g. `PROJ-123`). When `None`, the default pattern
    /// is used: `\b([A-Z][A-Z0-9]{0,9})-(\d+)\b` (uppercase keys, max
    /// 10-char prefix). Override to support lowercase keys (`proj-123`) or
    /// project prefixes longer than 10 characters.
    ///
    /// Validated at config-load time: invalid patterns cause [`Config::load`]
    /// to return an error.
    #[serde(default)]
    pub ticket_regex: Option<String>,

    /// Whether to fetch the JIRA issues referenced by commit messages and
    /// write them into `work_items`.
    ///
    /// Defaults to `true` (#5219), as all four providers do — see
    /// [`GithubConfig::fetch_on_reference`] for the reasoning and the accepted
    /// cost. This flag governs only the reference-driven pull inside
    /// `tga collect`; `tga jira sync` is a separate, explicitly invoked path
    /// that populates the transition and comment tables and is unaffected.
    ///
    /// Known cost: an upgrade starts issuing one issue lookup per detected key
    /// on the first `tga collect`. Set this to `false` to opt out.
    #[serde(default = "default_true")]
    pub fetch_on_reference: bool,
}

/// The current user's home directory, as `$HOME`.
///
/// Why: `expand_path` and [`aliases::AliasFile::load`] both need it, and a
/// separate `$HOME` read in each left two tests that could only be steered by
/// mutating the process environment (#5313).
/// What: returns `$HOME` as a path, or `None` when the variable is unset.
/// Test: covered through `expand_path`'s callers; the expansion rule itself is
/// proven env-free by `expand_path_with_home_*`.
pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Expand a leading `~` in a path to the current user's home directory.
///
/// Returns the path unchanged if it does not start with `~`. If `~` is
/// present but the home directory cannot be determined, the path is also
/// returned unchanged.
pub fn expand_path(path: &Path) -> PathBuf {
    // #5313: read $HOME here so the expansion rule below stays pure.
    expand_path_with(path, home_dir().as_deref())
}

/// Expand a leading `~` in `path` against an explicitly supplied `home`.
///
/// Why (#5313): [`expand_path`] reads `$HOME`, so any test of tilde expansion —
/// or of a caller that expands a tilde path — had to mutate the process
/// environment, which is `unsafe` under the 2024 edition and races every other
/// thread `cargo test` runs in parallel. Taking the home directory as an
/// argument makes the rule provable without touching global state.
/// What: `~/rest` becomes `home/rest` and a bare `~` becomes `home`; every
/// other shape, and any shape at all when `home` is `None`, is returned
/// unchanged. A path that is not valid UTF-8 is returned unchanged.
/// Test: `expand_path_with_home_tilde_slash`, `expand_path_with_home_bare_tilde`,
/// `expand_path_with_home_passthrough`, `expand_path_with_home_none`.
pub(crate) fn expand_path_with(path: &Path, home: Option<&Path>) -> PathBuf {
    let s = match path.to_str() {
        Some(s) => s,
        None => return path.to_path_buf(),
    };
    if let Some(rest) = s.strip_prefix("~/") {
        if let Some(home) = home {
            return home.join(rest);
        }
    } else if s == "~" {
        if let Some(home) = home {
            return home.to_path_buf();
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
mod expand_path_tests {
    use super::expand_path_with;
    use std::path::{Path, PathBuf};

    /// `~/rest` joins onto the supplied home directory.
    #[test]
    fn expand_path_with_home_tilde_slash() {
        assert_eq!(
            expand_path_with(
                Path::new("~/data/tga.db"),
                Some(Path::new("/home/testuser"))
            ),
            PathBuf::from("/home/testuser/data/tga.db")
        );
    }

    /// A bare `~` becomes the home directory itself.
    #[test]
    fn expand_path_with_home_bare_tilde() {
        assert_eq!(
            expand_path_with(Path::new("~"), Some(Path::new("/home/testuser"))),
            PathBuf::from("/home/testuser")
        );
    }

    /// Paths without a leading `~` are returned unchanged, including ones that
    /// merely contain a tilde.
    #[test]
    fn expand_path_with_home_passthrough() {
        let home = Some(Path::new("/home/testuser"));
        assert_eq!(
            expand_path_with(Path::new("/var/data/tga.db"), home),
            PathBuf::from("/var/data/tga.db")
        );
        assert_eq!(
            expand_path_with(Path::new("data/tga.db"), home),
            PathBuf::from("data/tga.db")
        );
        assert_eq!(
            expand_path_with(Path::new("~user/data"), home),
            PathBuf::from("~user/data"),
            "only `~/` and a bare `~` expand; `~user` is not a home reference"
        );
    }

    /// With no home directory known, a tilde path is returned unchanged rather
    /// than expanded against a fabricated root.
    #[test]
    fn expand_path_with_home_none() {
        assert_eq!(
            expand_path_with(Path::new("~/data/tga.db"), None),
            PathBuf::from("~/data/tga.db")
        );
        assert_eq!(expand_path_with(Path::new("~"), None), PathBuf::from("~"));
    }
}

impl Config {
    /// Load a YAML configuration from disk.
    ///
    /// # Errors
    ///
    /// - [`TgaError::IoError`] if the file cannot be read.
    /// - [`TgaError::SerdeYamlError`] if YAML parsing fails.
    /// - [`TgaError::ConfigError`] if any user-supplied `ticket_regex`
    ///   (JIRA, GitHub, Linear) is not a valid regular expression, or a
    ///   top-level key is `jev`, starts with `llm.`, or names a `llm.jev:`
    ///   option (#111).
    pub fn load(path: &Path) -> Result<Config> {
        let resolved = expand_path(path);
        tracing::debug!(path = %resolved.display(), "loading config");
        let text = std::fs::read_to_string(&resolved)?;
        // #111: a misplaced `jev:` or `llm.*` key must not load silently.
        llm::reject_misplaced_top_level_keys(&text)?;
        let mut cfg: Config = serde_yaml::from_str(&text)?;
        // #111: relative paths in the file are relative to the file, not CWD.
        if let Some(dir) = resolved.parent() {
            relative_paths::anchor_relative_paths(&mut cfg, dir, home_dir().as_deref());
        }
        cfg.source_path = Some(resolved);
        cfg.validate_ticket_regexes()?;
        // #266: every load path checks `github_repo` with the one slug rule.
        cfg.validate_github_repos()?;
        // #178: a budget too small to hold a commit fails the load.
        cfg.llm
            .as_ref()
            .map(LlmConfig::validate_input_budget)
            .transpose()?;
        Ok(cfg)
    }

    /// Reject any `repositories[].github_repo` that is not `owner/name`.
    ///
    /// Why (#266): a malformed override must fail the load, not drop the
    /// repo from GitHub collection at run time.
    /// What: checks each set value with [`split_github_slug`], the rule the
    /// collector's `parse_slug` also uses.
    /// Test: `repo_resolver_tests::load_rejects_malformed_github_repo`.
    fn validate_github_repos(&self) -> Result<()> {
        for r in &self.repositories {
            if let Some(slug) = &r.github_repo {
                if split_github_slug(slug).is_none() {
                    return Err(TgaError::ConfigError(format!(
                        "repositories[].github_repo must be 'owner/name', got '{slug}' (path {})",
                        r.path.display()
                    )));
                }
            }
        }
        Ok(())
    }

    /// Validate every user-supplied `ticket_regex` in the config.
    ///
    /// Why: surfaces invalid regexes immediately at load time rather than
    /// at first use deep inside the pipeline, with a clear error message
    /// naming the offending section.
    /// What: compiles `jira.ticket_regex`, `github.ticket_regex`,
    /// `linear.ticket_regex`, and `pm.azure_devops.ticket_regex` if present;
    /// returns the first failure.
    /// Test: load a config with `jira.ticket_regex: "["` and assert the
    /// returned error is `TgaError::ConfigError` mentioning `jira`.
    fn validate_ticket_regexes(&self) -> Result<()> {
        fn check(section: &str, pat: &Option<String>) -> Result<()> {
            if let Some(p) = pat {
                regex::Regex::new(p).map_err(|e| {
                    TgaError::ConfigError(format!(
                        "{section}.ticket_regex is not a valid regular expression: {e}"
                    ))
                })?;
            }
            Ok(())
        }
        if let Some(jira) = &self.jira {
            check("jira", &jira.ticket_regex)?;
        }
        if let Some(gh) = &self.github {
            check("github", &gh.ticket_regex)?;
        }
        if let Some(linear) = &self.linear {
            check("linear", &linear.ticket_regex)?;
        }
        // `pm.azure_devops.ticket_regex` is a non-Option String (serde
        // applies `default_ticket_regex` when omitted), so check it as
        // `Some(_)` regardless of whether the user customised it. Issue
        // #90: this used to be unchecked and bad patterns failed in the
        // middle of collection.
        if let Some(adc) = self.azure_devops_config() {
            check("pm.azure_devops", &Some(adc.ticket_regex.clone()))?;
        }
        // DORA failure signals (issue #208) and deployment-tag pattern
        // (#207) are user-supplied regexes; reject malformed values at
        // load time rather than mid-pipeline.
        if let Some(dora) = &self.dora {
            check(
                "dora.deployment_tag_pattern",
                &Some(dora.deployment_tag_pattern.clone()),
            )?;
            for (i, sig) in dora.failure_signals.iter().enumerate() {
                let label = format!("dora.failure_signals[{i}].commit_message_pattern");
                check(&label, &sig.commit_message_pattern)?;
            }
        }
        Ok(())
    }

    /// Directory containing the loaded config file, if known.
    ///
    /// Returns the parent of [`Config::source_path`]; used to resolve
    /// relative paths declared inside the config (e.g.
    /// [`Config::aliases_file`]).
    pub fn config_dir(&self) -> Option<&Path> {
        self.source_path.as_deref().and_then(|p| p.parent())
    }

    /// Resolve identity aliases from either the Python-compatible
    /// [`Config::developer_aliases`] map or from [`TeamConfig::members`].
    ///
    /// `developer_aliases` (when non-empty) takes precedence. The returned
    /// map is keyed by canonical name; values are the list of email
    /// addresses or login aliases that should resolve to that name.
    pub fn resolved_aliases(&self) -> HashMap<String, Vec<String>> {
        // Fall back to whatever we can resolve without surfacing errors;
        // callers that need to fail loudly on a bad `aliases_file` should
        // use [`Config::resolved_alias_map`] directly.
        match self.resolved_alias_map(self.config_dir()) {
            Ok(map) if !map.is_empty() => map,
            _ => {
                if let Some(team) = &self.team {
                    team.members
                        .iter()
                        .map(|m| (m.name.clone(), team_member_alias_list(m)))
                        .collect()
                } else {
                    HashMap::new()
                }
            }
        }
    }

    /// Resolve the full alias map by merging inline [`Config::developer_aliases`]
    /// with entries loaded from an external [`Config::aliases_file`] (if set).
    ///
    /// Merge semantics: external file entries **override** inline entries
    /// with the same canonical name. Entries in inline that are not in the
    /// external file are kept as-is.
    ///
    /// Path resolution for `aliases_file`:
    /// 1. Leading `~` is expanded to the user's home directory.
    /// 2. If still relative, resolved against `config_dir` if provided,
    ///    otherwise against the current working directory.
    ///
    /// # Errors
    ///
    /// Returns [`TgaError::ConfigError`] if [`Config::aliases_file`] is set
    /// but cannot be loaded or parsed.
    pub fn resolved_alias_map(
        &self,
        config_dir: Option<&Path>,
    ) -> Result<HashMap<String, Vec<String>>> {
        let mut merged = self.developer_aliases.clone();

        if let Some(rel) = &self.aliases_file {
            let expanded = expand_path(Path::new(rel));
            let resolved = if expanded.is_absolute() {
                expanded
            } else if let Some(dir) = config_dir {
                dir.join(expanded)
            } else {
                expanded
            };

            let external = AliasFile::load(&resolved).map_err(|e| {
                TgaError::ConfigError(format!(
                    "failed to load aliases_file {}: {e}",
                    resolved.display()
                ))
            })?;
            for (name, list) in external.to_alias_map() {
                // External overrides inline for matching canonical names.
                merged.insert(name, list);
            }
        }

        Ok(merged)
    }

    /// Convenience accessor for the Azure DevOps integration config, if any.
    ///
    /// Returns `Some(&AzureDevOpsConfig)` when `pm.azure_devops` is set in
    /// the YAML, otherwise `None`.
    pub fn azure_devops_config(&self) -> Option<&AzureDevOpsConfig> {
        self.pm.as_ref().and_then(|p| p.azure_devops.as_ref())
    }

    /// Resolve the effective database path, anchoring relative values to the
    /// config file's directory.
    ///
    /// Why: a bare `database: tga.db` or relative `database: data/tga.db` in the
    /// YAML must resolve against the config file's directory, not the process cwd.
    /// When `tga` runs under launchd/cron the cwd is often `/` or some unrelated
    /// directory, which would silently create a ghost database instead of opening
    /// the real one. Absolute and `~`-prefixed paths are unchanged.
    /// What: delegates to [`database_path::resolve`], passing the config-file
    /// directory from [`Config::config_dir`]. Returns `None` when `database:` is
    /// absent (caller applies the default via [`database_path::default_path`]).
    /// Test: see `database_path_*` tests in `config::database_path`.
    pub fn resolved_database_path(&self) -> Option<PathBuf> {
        database_path::resolve(self.database.as_deref(), self.config_dir())
    }

    /// The audit lookback window in ISO weeks, with the default folded in.
    ///
    /// Why (#5482): `audit.window_weeks` had no reader, so the only way to bound
    /// an audit was `tga audit --weeks` — and `trusty-audit` spawns `tga audit`
    /// without it. Resolving the default here rather than at the call site is
    /// what keeps the sweep's two consumers (the collect stage and PR metrics)
    /// reading one number instead of each applying its own fallback.
    /// What: `audit.window_weeks` when set, else [`DEFAULT_AUDIT_WINDOW_WEEKS`].
    /// The CLI flag outranks both, and applies that precedence in
    /// [`crate::audit::run_full_sweep`].
    /// Test: `tests::audit_window_weeks_reads_the_config_value`,
    /// `tests::audit_window_weeks_defaults_when_the_section_is_absent`.
    pub fn audit_window_weeks(&self) -> u32 {
        self.audit
            .as_ref()
            .and_then(|a| a.window_weeks)
            .unwrap_or(DEFAULT_AUDIT_WINDOW_WEEKS)
    }

    /// Validate cross-field invariants of the config.
    ///
    /// # Errors
    ///
    /// Returns [`TgaError::ValidationError`] if any invariant is violated,
    /// or [`TgaError::ConfigError`] propagated from per-integration
    /// validators (e.g. Azure DevOps URL checks).
    pub fn validate(&self) -> Result<()> {
        if self.repositories.is_empty() {
            return Err(TgaError::ValidationError(
                "at least one repository must be configured".into(),
            ));
        }
        for r in &self.repositories {
            if r.path.as_os_str().is_empty() {
                return Err(TgaError::ValidationError(
                    "repository.path must not be empty".into(),
                ));
            }
        }
        if let Some(adzo_config) = self.azure_devops_config() {
            adzo_config.validate()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn azdo_cfg_with_regex(pat: &str) -> AzureDevOpsConfig {
        AzureDevOpsConfig {
            organization_url: "https://dev.azure.com/myorg".into(),
            pat: "secret".into(),
            project: Some("MyProject".into()),
            projects: vec![],
            ticket_regex: pat.into(),
            team_keys: vec![],
            fetch_on_reference: true,
            fetch_prs: false,
        }
    }

    fn cfg_with_ado_regex(pat: &str) -> Config {
        Config {
            pm: Some(PmConfig {
                azure_devops: Some(azdo_cfg_with_regex(pat)),
            }),
            ..Config::default()
        }
    }

    #[test]
    fn validate_ticket_regexes_accepts_valid_ado_pattern() {
        // Regression test for #90: a configured pm.azure_devops.ticket_regex
        // is reachable from validate_ticket_regexes and accepted when valid.
        cfg_with_ado_regex(r"#(\d{4,8})\b")
            .validate_ticket_regexes()
            .expect("valid ADO regex accepted");
    }

    #[test]
    fn validate_ticket_regexes_rejects_bad_ado_pattern() {
        // Regression test for #90: a malformed pm.azure_devops.ticket_regex
        // must fail at config load, not deep inside the collector.
        let err = cfg_with_ado_regex("[unclosed")
            .validate_ticket_regexes()
            .expect_err("malformed ADO ticket_regex must be rejected");
        let msg = format!("{err}");
        assert!(
            msg.contains("pm.azure_devops"),
            "error should name the section: {msg}"
        );
        assert!(
            msg.contains("ticket_regex"),
            "error should name the field: {msg}"
        );
    }

    /// Why: `deny_unknown_fields` on `ClassificationConfig` closes the
    /// silent-drop bug class. An unknown key under `classification:` (e.g. a
    /// YAML typo) must be rejected loudly at parse time.
    /// What: deserialize a `ClassificationConfig` fragment containing an
    /// unknown field and assert the result is `Err`.
    /// Test: pure deserialization regression guard.
    #[test]
    fn classification_config_unknown_field_is_rejected() {
        // `rules_path:` is a plausible typo for `rules_file:`.
        let yaml = "rules_path: ./my-rules.yaml\nuse_llm: false\n";
        let result: std::result::Result<ClassificationConfig, serde_yaml::Error> =
            serde_yaml::from_str(yaml);
        assert!(
            result.is_err(),
            "ClassificationConfig with unknown `rules_path:` must be rejected"
        );
    }

    /// Why: the `llm:` YAML section must deserialize into `Config.llm` with
    /// the correct provider, env-var name, and model.
    /// What: parse a YAML snippet with all four `llm:` fields set.
    /// Test: pure deserialization.
    #[test]
    fn llm_config_parses_from_yaml() {
        let yaml = "llm:\n  source: openrouter\n  api_key_env: MY_KEY\n  model: gpt-4o-mini\n";
        let cfg: Config = serde_yaml::from_str(yaml).expect("parse config");
        let llm = cfg.llm.expect("llm section");
        assert_eq!(llm.source, LlmSource::Openrouter);
        assert_eq!(llm.api_key_env, "MY_KEY");
        assert_eq!(llm.model.as_deref(), Some("gpt-4o-mini"));
        assert!(llm.region.is_none());
    }

    /// Why: `bedrock` must parse as `LlmSource::Bedrock` (not a variant of
    /// another name); a typo in the serde rename would silently fall through.
    /// What: parse `source: bedrock` and assert the variant.
    /// Test: pure deserialization.
    #[test]
    fn llm_source_bedrock_parses() {
        let yaml = "source: bedrock\napi_key_env: IGNORED\nregion: us-west-2\n";
        let llm: LlmConfig = serde_yaml::from_str(yaml).expect("parse llm config");
        assert_eq!(llm.source, LlmSource::Bedrock);
        assert_eq!(llm.region.as_deref(), Some("us-west-2"));
    }

    /// Why: `LlmConfig::default()` must produce `source: openrouter` and the
    /// canonical env-var name so the YAML-absent case works end-to-end.
    /// What: call `LlmConfig::default()` and assert the two key fields.
    /// Test: pure construction.
    #[test]
    fn llm_source_defaults_to_openrouter() {
        let llm = LlmConfig::default();
        assert_eq!(llm.source, LlmSource::Openrouter);
        assert_eq!(llm.api_key_env, "OPENROUTER_API_KEY");
    }

    /// Why: #5304 — `DoraConfig::default()` is what `config.dora` collapses to
    /// when the YAML carries no `dora:` block, so it must be indistinguishable
    /// from a `dora:` block with every field omitted. A derived `Default` made
    /// them differ and left `deployment_source` empty.
    /// What: parse a config with a present-but-empty `dora:` block and assert
    /// it equals `DoraConfig::default()` field for field.
    /// Test: pure deserialization plus construction.
    #[test]
    fn dora_default_matches_empty_dora_block() {
        let yaml = "version: \"1.0\"\nrepositories: []\ndora: {}\n";
        let cfg: Config = serde_yaml::from_str(yaml).expect("parse config");
        let parsed = cfg.dora.expect("dora block present");
        let defaulted = DoraConfig::default();

        assert_eq!(parsed.deployment_source, "git_tags");
        assert_eq!(defaulted.deployment_source, parsed.deployment_source);
        assert_eq!(
            defaulted.deployment_tag_pattern,
            parsed.deployment_tag_pattern
        );
        assert_eq!(defaulted.production_branch, parsed.production_branch);
        assert_eq!(defaulted.deployment_workflow, parsed.deployment_workflow);
        assert_eq!(
            defaulted.failure_signals.len(),
            parsed.failure_signals.len()
        );
        assert_eq!(defaulted.datadog_dir, parsed.datadog_dir);
    }

    /// Why: #137 — a derived `FailureSignal::default()` gave `within_hours: 0`,
    /// which `commands::dora` turned into a window matching no commit.
    /// What: an empty signal from YAML equals `FailureSignal::default()`.
    #[test]
    fn failure_signal_default_matches_empty_yaml() {
        let parsed: FailureSignal = serde_yaml::from_str("{}").expect("parse signal");
        let defaulted = FailureSignal::default();

        assert_eq!(parsed.within_hours, 48);
        assert_eq!(defaulted.within_hours, parsed.within_hours);
        assert_eq!(defaulted.work_type, parsed.work_type);
        assert_eq!(defaulted.on_branch, parsed.on_branch);
        assert_eq!(
            defaulted.commit_message_pattern,
            parsed.commit_message_pattern
        );
    }

    /// Why: `anthropic-api` uses a hyphen in the YAML value; a missing serde
    /// rename would break parsing (serde would look for `anthropic_api`).
    /// What: parse `source: anthropic-api` and assert the variant.
    /// Test: pure deserialization.
    #[test]
    fn llm_source_anthropic_api_parses() {
        let yaml = "source: anthropic-api\n";
        let llm: LlmConfig = serde_yaml::from_str(yaml).expect("parse llm config");
        assert_eq!(llm.source, LlmSource::AnthropicApi);
    }

    /// Why (#111): a whole config with `llm: { source: jev }` must load,
    /// with the Jev options nested under `llm.jev`.
    /// What: parse a `Config` naming the jev source and one sensitive term.
    /// Test: pure deserialization.
    #[test]
    fn llm_source_jev_parses_in_a_full_config() {
        let yaml =
            "repositories: []\nllm:\n  source: jev\n  jev:\n    sensitive_terms: [ledgerd]\n";
        let cfg: Config = serde_yaml::from_str(yaml).expect("parse config");
        let llm = cfg.llm.expect("llm section");
        assert_eq!(llm.source, LlmSource::Jev);
        assert_eq!(llm.effective_api_key_env(), JEV_API_KEY_ENV);
        assert_eq!(llm.jev.sensitive_terms, ["ledgerd"]);
        assert_eq!(llm.jev.budget_usd, JEV_DEFAULT_BUDGET_USD);
    }

    /// Why: single-string `rules_file:` (old form) must still parse via the
    /// alias and coerce to a single-element Vec<PathBuf> (#445 batch C).
    /// What: parse `rules_file: ./my-rules.yaml` and assert one-element vec.
    /// Test: back-compat regression guard.
    #[test]
    fn rules_files_single_string_back_compat() {
        let yaml = "rules_file: ./my-rules.yaml\nuse_llm: false\n";
        let cfg: ClassificationConfig =
            serde_yaml::from_str(yaml).expect("parse classification config");
        assert_eq!(cfg.rules_files.len(), 1);
        assert_eq!(
            cfg.rules_files[0],
            std::path::PathBuf::from("./my-rules.yaml")
        );
    }

    /// Why: `rules_files:` (list form) must parse into a Vec<PathBuf> with
    /// all entries preserved in order (#445 batch C).
    /// What: parse a two-element list and assert both paths and their order.
    /// Test: pure deserialization.
    #[test]
    fn rules_files_list_parses() {
        let yaml = "rules_files:\n  - ~/base-rules.yaml\n  - ./project.yaml\n";
        let cfg: ClassificationConfig =
            serde_yaml::from_str(yaml).expect("parse classification config");
        assert_eq!(cfg.rules_files.len(), 2);
        assert_eq!(
            cfg.rules_files[0],
            std::path::PathBuf::from("~/base-rules.yaml")
        );
        assert_eq!(
            cfg.rules_files[1],
            std::path::PathBuf::from("./project.yaml")
        );
    }

    /// Why: `repo_categories:` must deserialize into a HashMap<String, String>
    /// (#445 batch C).
    /// What: parse a two-entry map and assert the values.
    /// Test: pure deserialization.
    #[test]
    fn repo_categories_parses() {
        let yaml =
            "repo_categories:\n  infra-api: platform_infrastructure\n  data-pipeline: data_engineering\n";
        let cfg: ClassificationConfig =
            serde_yaml::from_str(yaml).expect("parse classification config");
        assert_eq!(
            cfg.repo_categories.get("infra-api").map(|s| s.as_str()),
            Some("platform_infrastructure")
        );
        assert_eq!(
            cfg.repo_categories.get("data-pipeline").map(|s| s.as_str()),
            Some("data_engineering")
        );
    }

    /// Why: `ClassificationConfig::default()` must initialize both new fields
    /// to their empty states (#445 batch C).
    /// What: construct default and assert rules_files.is_empty() and
    /// repo_categories.is_empty().
    /// Test: construction test.
    #[test]
    fn classification_config_default_has_empty_new_fields() {
        let cfg = ClassificationConfig::default();
        assert!(
            cfg.rules_files.is_empty(),
            "rules_files defaults to empty vec"
        );
        assert!(
            cfg.repo_categories.is_empty(),
            "repo_categories defaults to empty map"
        );
    }

    // -----------------------------------------------------------------------
    // GithubConfig serde / default tests (issue #742)
    // -----------------------------------------------------------------------

    /// Why: `github.orgs: [a, b]` must round-trip through serde so multi-org
    /// configs are parsed correctly.
    /// What: deserialize a YAML snippet with `orgs: [duettoresearch, hotstats]`
    /// and assert both entries are present.
    /// Test: pure deserialization.
    #[test]
    fn github_config_serde_orgs_list() {
        let yaml = "token: ghp_test\norgs:\n  - duettoresearch\n  - hotstats\nfetch_prs: true\n";
        let cfg: GithubConfig = serde_yaml::from_str(yaml).expect("parse");
        assert_eq!(
            cfg.orgs,
            vec!["duettoresearch".to_string(), "hotstats".to_string()]
        );
        assert!(cfg.org.is_none(), "org (singular) must be None");
    }

    /// Why: existing configs that only set `org: acme` must continue to
    /// deserialize without error — back-compat guarantee.
    /// What: deserialize a minimal YAML with `org: acme` only.
    /// Test: assert org=Some("acme"), orgs is empty.
    #[test]
    fn github_config_serde_back_compat_singular_org() {
        let yaml = "token: ghp_x\norg: acme\nfetch_prs: true\n";
        let cfg: GithubConfig = serde_yaml::from_str(yaml).expect("parse");
        assert_eq!(cfg.org.as_deref(), Some("acme"));
        assert!(cfg.orgs.is_empty(), "orgs must default to empty");
    }

    /// Why: `fetch_pr_reviews` defaults to `true` when absent from YAML so
    /// reviewer data is collected by default (matching ADO behaviour).
    /// What: deserialize a minimal GitHub block without `fetch_pr_reviews`.
    /// Test: assert `fetch_pr_reviews == true`.
    #[test]
    fn github_config_fetch_pr_reviews_defaults_to_true() {
        let yaml = "fetch_prs: true\n";
        let cfg: GithubConfig = serde_yaml::from_str(yaml).expect("parse");
        assert!(
            cfg.fetch_pr_reviews,
            "fetch_pr_reviews must default to true"
        );
        assert_eq!(cfg.review_fetch_concurrency, 1);
    }

    /// Why: an operator can opt out of reviewer ingestion by setting
    /// `fetch_pr_reviews: false`; the default-override serde path must honour it.
    /// What: deserialize with `fetch_pr_reviews: false`.
    /// Test: assert the field is false.
    #[test]
    fn github_config_fetch_pr_reviews_can_be_disabled() {
        let yaml = "fetch_prs: true\nfetch_pr_reviews: false\n";
        let cfg: GithubConfig = serde_yaml::from_str(yaml).expect("parse");
        assert!(!cfg.fetch_pr_reviews);
    }

    /// Why: `review_fetch_concurrency` defaults to 1 when absent.
    /// What: parse YAML without the field; assert the default.
    /// Test: pure deserialization.
    #[test]
    fn github_config_review_fetch_concurrency_default() {
        let cfg: GithubConfig = serde_yaml::from_str("fetch_prs: true\n").expect("parse");
        assert_eq!(cfg.review_fetch_concurrency, 1);
    }

    /// Why: #245 — the reviewer pass is bounded unless the operator says
    /// otherwise, and `0` is the documented "no cap" value.
    /// What: parse YAML without the field, then with `0`.
    /// Test: pure deserialization.
    #[test]
    fn github_config_review_fetch_max_prs_defaults_to_500() {
        let cfg: GithubConfig = serde_yaml::from_str("fetch_prs: true\n").expect("parse");
        assert_eq!(cfg.review_fetch_max_prs, 500);
        let cfg: GithubConfig =
            serde_yaml::from_str("fetch_prs: true\nreview_fetch_max_prs: 0\n").expect("parse");
        assert_eq!(cfg.review_fetch_max_prs, 0);
    }

    /// Why: issue #2244 — a `team.members` entry with no `aliases:`
    /// sub-list used to resolve to an alias list containing only its own
    /// (empty) contribution, so `IdentityResolver::from_alias_map` derived
    /// `canon_email` as "" (the first alias-list entry containing `@`,
    /// which does not exist). Two such non-aliased members then collided
    /// on the same empty `canonical_email`, which is UNIQUE in the
    /// `authors` table.
    /// What: build a `Config` with two `team.members` entries, neither
    /// carrying an `aliases:` sub-list nor a `canonical_domain`, and
    /// assert `resolved_aliases()` seeds each member's `email` into its
    /// alias list so the two members resolve to distinct, non-empty
    /// canonical emails downstream.
    /// Test: this test — regression guard for #2244.
    #[test]
    fn resolved_aliases_seeds_primary_email_for_non_aliased_members() {
        let cfg = Config {
            team: Some(TeamConfig {
                members: vec![
                    TeamMember {
                        name: "Alice Alpha".into(),
                        email: "alice@example.com".into(),
                        aliases: vec![],
                    },
                    TeamMember {
                        name: "Bob Beta".into(),
                        email: "bob@example.com".into(),
                        aliases: vec![],
                    },
                ],
                aliases: HashMap::new(),
                canonical_domain: None,
            }),
            ..Config::default()
        };

        let resolved = cfg.resolved_aliases();
        let alice_aliases = resolved
            .get("Alice Alpha")
            .expect("Alice Alpha present in resolved aliases");
        let bob_aliases = resolved
            .get("Bob Beta")
            .expect("Bob Beta present in resolved aliases");

        assert!(
            alice_aliases.contains(&"alice@example.com".to_string()),
            "Alice's primary email must be seeded as an alias: {alice_aliases:?}"
        );
        assert!(
            bob_aliases.contains(&"bob@example.com".to_string()),
            "Bob's primary email must be seeded as an alias: {bob_aliases:?}"
        );

        // Downstream: IdentityResolver::from_alias_map derives canon_email
        // as the first alias-list entry containing '@'. Both members must
        // derive distinct, non-empty canonical emails — no collision.
        let resolver =
            crate::collect::identity::resolver::IdentityResolver::from_alias_map(&resolved);
        let (alice_name, alice_email) = resolver.resolve("whoever", "alice@example.com");
        let (bob_name, bob_email) = resolver.resolve("whoever", "bob@example.com");

        assert_eq!(alice_name, "Alice Alpha");
        assert_eq!(bob_name, "Bob Beta");
        assert!(
            !alice_email.is_empty(),
            "Alice's canonical email must not be empty"
        );
        assert!(
            !bob_email.is_empty(),
            "Bob's canonical email must not be empty"
        );
        assert_ne!(
            alice_email, bob_email,
            "distinct members must not collide on the same canonical_email"
        );
    }

    /// #5482: an `audit:` section states the window, and the accessor reads it
    /// from YAML rather than from a field a caller happened to set.
    #[test]
    fn audit_window_weeks_reads_the_config_value() {
        let yaml = "repositories: []\naudit:\n  window_weeks: 13\n";
        let cfg: Config = serde_yaml::from_str(yaml).expect("parse audit section");

        assert_eq!(cfg.audit_window_weeks(), 13);
    }

    /// An absent section, and a present section that names no window, both mean
    /// one year — never "unbounded". Every config written before `audit:`
    /// existed takes this path.
    #[test]
    fn audit_window_weeks_defaults_when_the_section_is_absent() {
        assert_eq!(
            Config::default().audit_window_weeks(),
            DEFAULT_AUDIT_WINDOW_WEEKS
        );
        assert_eq!(DEFAULT_AUDIT_WINDOW_WEEKS, 52);

        let cfg: Config = serde_yaml::from_str("repositories: []\naudit: {}\n").expect("parse");
        assert_eq!(cfg.audit_window_weeks(), DEFAULT_AUDIT_WINDOW_WEEKS);
    }
}
