//! `tga` — the trusty-git-analytics command-line binary.
//!
//! Wires together the library modules (`core`, `collect`, `classify`,
//! `report`) behind a clap subcommand interface.

#![warn(missing_docs)]
// docs.rs builds a release's documentation once, from the uploaded tarball,
// so a broken intra-doc link is baked into that version forever and only a new
// release can correct it. Deny keeps this crate at zero rather than letting the
// ratchet in `scripts/check_rustdoc_links.sh` absorb a new one.
#![deny(rustdoc::broken_intra_doc_links)]

use tga::commands;

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use tracing_subscriber::EnvFilter;

use tga::core::config::{database_path, Config, ConfigValidator};
use tga::core::db::Database;

use crate::commands::aliases::AliasesArgs;
use crate::commands::args::{
    AnalyzeArgs, ClassifyArgs, CollectArgs, DeploymentsSubcommandArgs, IncidentsSubcommandArgs,
    JiraSubcommandArgs, LinearSubcommand, LinearSubcommandArgs, ReportArgs, TuiArgs,
};
use crate::commands::audit::AuditArgs;
use crate::commands::author::AuthorArgs;
use crate::commands::backfill::BackfillArgs;
use crate::commands::correlate::CorrelateArgs;
use crate::commands::dora::DoraArgs;
use crate::commands::eval::EvalArgs;
use crate::commands::inspect::InspectArgs;
use crate::commands::install::InstallArgs;
use crate::commands::override_cmd::OverrideArgs;
use crate::commands::pr_commits::PrCommitsArgs;
use crate::commands::pr_metrics::PrMetricsArgs;
use crate::commands::profile::ProfileArgs;
use crate::commands::rules::RulesArgs;

/// Top-level CLI parser.
#[derive(Parser, Debug)]
#[command(
    name = "tga",
    about = "trusty-git-analytics — developer productivity analytics",
    long_about = "trusty-git-analytics — developer productivity analytics.\n\n\
        Three-stage pipeline: collect → classify → report. Run `tga analyze` \
        for the full pipeline, or invoke each stage individually.\n\n\
        Architecture decisions are documented in docs/trusty-git-analytics/decisions/. See \
        docs/trusty-git-analytics/decisions/README.md for the format and process.",
    version,
    propagate_version = true
)]
struct Cli {
    /// Path to config file (default: ./config.yaml).
    #[arg(short, long, default_value = "config.yaml", global = true)]
    config: PathBuf,

    /// Path to SQLite database.
    ///
    /// Precedence (highest first):
    /// 1. This flag, when explicitly supplied.
    /// 2. `database:` field in the YAML config file.
    /// 3. Default `tga.db`, resolved relative to the config file's directory
    ///    (or the current directory when no config file is loaded).
    ///
    /// Relative paths in options 2 and 3 are anchored to the config file's
    /// directory, not to cwd — this ensures cron/launchd jobs running from an
    /// arbitrary working directory still open the correct database.
    /// Absolute paths and `~`-prefixed paths are never modified.
    #[arg(short, long, global = true)]
    database: Option<PathBuf>,

    /// Verbosity level (-v, -vv, -vvv). Shortcut for `--log`.
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,

    /// Log level: error, warn, info, debug, trace. Overrides `-v`.
    /// The `RUST_LOG` environment variable, if set, takes precedence
    /// over this flag.
    #[arg(long, value_name = "LEVEL", global = true)]
    log: Option<LogLevel>,

    #[command(subcommand)]
    command: Commands,
}

/// Log level values accepted by the `--log` global flag.
#[derive(Copy, Clone, Debug, ValueEnum)]
#[clap(rename_all = "lower")]
enum LogLevel {
    /// Errors only.
    Error,
    /// Warnings and errors.
    Warn,
    /// Informational messages and above.
    Info,
    /// Debug messages and above.
    Debug,
    /// Trace (most verbose).
    Trace,
}

impl From<LogLevel> for tracing::Level {
    fn from(l: LogLevel) -> Self {
        match l {
            LogLevel::Error => tracing::Level::ERROR,
            LogLevel::Warn => tracing::Level::WARN,
            LogLevel::Info => tracing::Level::INFO,
            LogLevel::Debug => tracing::Level::DEBUG,
            LogLevel::Trace => tracing::Level::TRACE,
        }
    }
}

/// Top-level subcommands.
#[derive(Subcommand, Debug)]
enum Commands {
    /// Per-engineer drill-down report for a single canonical identity.
    Author(AuthorArgs),
    /// Run the full pipeline: collect → classify → report.
    Analyze(AnalyzeArgs),
    /// Collect commits from git repositories into the database (Stage 1).
    Collect(CollectArgs),
    /// Classify collected commits using the four-tier cascade (Stage 2).
    Classify(ClassifyArgs),
    /// Link commits and pull requests to stored board items (no network) (#272).
    Correlate(CorrelateArgs),
    /// Generate productivity reports from classified commits (Stage 3).
    Report(ReportArgs),
    /// Aggregate pull-request metrics per engineer.
    PrMetrics(PrMetricsArgs),
    /// Store each merged GitHub PR's full commit list from local git refs (#329).
    PrCommits(PrCommitsArgs),
    /// Longitudinal per-contributor quality profile (#5465).
    Profile(ProfileArgs),
    /// Interactive configuration wizard for first-time setup.
    Install(InstallArgs),
    /// List, merge, or manage developer identity aliases.
    Aliases(AliasesArgs),
    /// Retroactive maintenance: re-run ticket-id extraction, effort scoring, or reachability.
    Backfill(BackfillArgs),
    /// Manage manual classification overrides (Tier 0 of the cascade).
    Override(OverrideArgs),
    /// Introspect or validate the active classification rule set.
    Rules(RulesArgs),
    /// DORA deployment-event ingestion and management.
    Deployments(DeploymentsSubcommandArgs),
    /// DORA incident ingestion and management.
    Incidents(IncidentsSubcommandArgs),
    /// Compute and display DORA metrics (lead time, deployment frequency, MTTR, CFR).
    Dora(DoraArgs),
    /// JIRA status-transition and comment ingestion (issue #3966).
    Jira(JiraSubcommandArgs),
    /// Linear bulk team issue-set sync and freshness (issue #7139), and the
    /// delivery metrics over it (#190).
    Linear(LinearSubcommandArgs),
    /// Interactive terminal UI: repo picker, live progress, correlation results (#5197).
    Tui(TuiArgs),
    /// One-shot acquisition-diligence sweep over an org or configured repo set (#5235).
    Audit(AuditArgs),
    /// Show the live database schema, or attest what it holds (#5218).
    Inspect(InspectArgs),
    /// Classifier precision harness: draw a labelling sample, score the labels (#111).
    Eval(EvalArgs),

    /// Manage inference provider configuration (API keys) — the universal
    /// `config keys set/list/test/unset` surface shared by every trusty-*
    /// binary (epic #2400 Wave 1, #2405).
    Config(trusty_common::inference::config::ConfigCommand),
}

/// Run config validation and decide whether the caller should exit.
///
/// Returns `Ok(true)` when the caller should exit cleanly after this call
/// — i.e. `--validate-only` was passed and validation succeeded. Returns
/// `Ok(false)` to continue with command execution. Returns `Err` when
/// validation produced errors *and* `--no-validate` was not set; the
/// errors are also printed to stderr for the user.
fn run_validation(config: &Config, no_validate: bool, validate_only: bool) -> anyhow::Result<bool> {
    if no_validate {
        if validate_only {
            tracing::warn!("--no-validate overrides --validate-only; exiting without checks");
            return Ok(true);
        }
        tracing::debug!("--no-validate: skipping configuration pre-flight checks");
        return Ok(false);
    }

    let errors = ConfigValidator::new(config).validate();
    if errors.is_empty() {
        if validate_only {
            println!("Configuration OK.");
            return Ok(true);
        }
        return Ok(false);
    }

    eprintln!("Configuration validation found {} error(s):", errors.len());
    for e in &errors {
        eprintln!("  - {e}");
    }
    Err(anyhow::anyhow!(
        "configuration validation failed ({} error(s)); use --no-validate to skip",
        errors.len()
    ))
}

/// How `main` opens the database for a command (#189).
enum DryRunOpen {
    /// Not a dry run: the creating, migrating, WAL open.
    No,
    /// A dry run whose pipeline runs on its own in-memory shadow database.
    Shadow,
    /// A dry run that reads the real file: read-only, never migrated.
    ReadOnly,
}

/// Classify `command` by how its database must be opened.
///
/// Why: #189 — `--dry-run` is read inside each command, after `main` has
/// already migrated the file, so `main` has to decide before the open.
/// What: `collect`/`analyze` dry runs get [`DryRunOpen::Shadow`]; `backfill`,
/// `linear sync` and `jira sync` dry runs get [`DryRunOpen::ReadOnly`];
/// everything else [`DryRunOpen::No`]. `profile` is dispatched before this
/// point and opens read-only itself.
/// Test: `tests/dry_run_no_migrate.rs`.
fn dry_run_open(command: &Commands) -> DryRunOpen {
    match command {
        Commands::Collect(a) if a.dry_run => DryRunOpen::Shadow,
        Commands::Analyze(a) if a.dry_run => DryRunOpen::Shadow,
        Commands::Backfill(a) if a.dry_run => DryRunOpen::ReadOnly,
        Commands::Linear(a) if a.is_dry_run() => DryRunOpen::ReadOnly,
        Commands::Jira(a) if a.is_dry_run() => DryRunOpen::ReadOnly,
        _ => DryRunOpen::No,
    }
}

/// Bundled declarative help config (issue #216). Loaded once per process.
///
/// Why: every standalone trusty-* binary embeds its `help.yaml` via
/// `include_str!` so the workspace-shared `trusty_common::help::suggest`
/// helper can propose corrections for typos in unknown subcommands.
/// What: `LazyLock<HelpConfig>` parsed from `help.yaml` at first access.
/// Test: parse coverage lives in `trusty-common`; this site is exercised
/// manually via `tga analize`.
static HELP: std::sync::LazyLock<trusty_common::help::HelpConfig> =
    std::sync::LazyLock::new(|| {
        trusty_common::help::load_help(include_str!("../help.yaml"))
            .expect("tga help.yaml is bundled and valid")
    });

/// Process entry point.
///
/// Why: a plain `#[tokio::main]` builds a multi-threaded runtime and, on
/// return, drops it — which blocks until every background task the runtime
/// spawned has finished. `reqwest`'s default `Client` keeps idle HTTP
/// keep-alive connections in a pool whose reaper runs as such a background
/// task; against a live server (e.g. JIRA/Atlassian) those sockets linger up
/// to the pool idle timeout (~90s). The result is that `tga classify` with
/// external sources enabled finishes all work, prints its summary, then hangs
/// ~120s at exit waiting on the runtime drop before the process finally
/// terminates (issue #397, bug 1).
/// What: builds the multi-threaded runtime explicitly, runs the async body to
/// completion, then calls [`tokio::runtime::Runtime::shutdown_timeout`] with a
/// zero deadline so any still-idle connection-pool tasks are dropped
/// immediately instead of blocking the process exit. All real work is already
/// awaited inside `run`, so nothing useful is discarded.
/// Test: `cargo test -p tga` (the existing suite) plus the manual repro in the
/// issue; clean-exit timing is host-dependent so it is not unit-asserted.
fn main() -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(run());
    // #334: an interrupted run never returns its result; the watcher ends it.
    tga::core::interrupt::hold_if_interrupted();
    // Drop idle background tasks (e.g. reqwest's keep-alive connection pool)
    // immediately rather than waiting on the runtime's default drop, which
    // would block until those tasks wind down on their own.
    runtime.shutdown_timeout(std::time::Duration::from_secs(0));
    result
}

/// Async program body, invoked by [`main`] on an explicit runtime.
///
/// Why: split out from `main` so the runtime can be shut down with a bounded
/// timeout after the body completes (see [`main`]).
/// What: parses CLI args, initializes tracing/config, opens the DB, and
/// dispatches the chosen subcommand.
/// Test: exercised end-to-end by every CLI invocation; per-command behavior is
/// covered by each command module's tests.
async fn run() -> anyhow::Result<()> {
    // Why: parse via `try_parse` so we can attach the workspace-shared
    // "did you mean?" suggestion (issue #216) before exiting on a clap error.
    let argv: Vec<String> = std::env::args().collect();
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            e.print().ok();
            if matches!(
                e.kind(),
                clap::error::ErrorKind::InvalidSubcommand | clap::error::ErrorKind::UnknownArgument
            ) {
                trusty_common::help::print_suggestion_hint(&argv, &HELP);
            }
            std::process::exit(e.exit_code());
        }
    };

    // Initialize tracing. Precedence: RUST_LOG env var > --log flag > -v count.
    // Default (no flags) is WARN.
    let level: tracing::Level = if let Some(l) = cli.log {
        l.into()
    } else {
        match cli.verbose {
            0 => tracing::Level::WARN,
            1 => tracing::Level::INFO,
            2 => tracing::Level::DEBUG,
            _ => tracing::Level::TRACE,
        }
    };
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level.to_string()));
    // #5197: `tga tui` owns the alternate screen, and stderr is the same
    // device — a `warn!` from the collect pipeline lands inside the drawn frame
    // and ratatui never repaints those cells, so it is permanent for the
    // session. For that one subcommand the writer becomes a `LogCapture` the
    // TUI arms and drains into its ACTIVITY pane, and ANSI is off because those
    // lines are re-rendered as ratatui text rather than written to a terminal.
    // Every other subcommand logs to stderr; nothing here changes
    // `trusty_common::init_tracing` for any other binary.
    // #111: `fmt()` defaults to stdout, which mixed log lines into output that
    // callers pipe (`tga eval`, `--format json`); stdout carries only command
    // output.
    let log_capture = commands::tui::LogCapture::new();
    if matches!(cli.command, Commands::Tui(_)) {
        tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .with_writer(log_capture.clone())
            .with_ansi(false)
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .with_writer(std::io::stderr)
            .init();
    }

    // #334: the commands that run collect phases log each open phase's end on
    // SIGTERM/SIGINT; every other command keeps the default signal action.
    if matches!(
        cli.command,
        Commands::Collect(_) | Commands::Analyze(_) | Commands::Audit(_) | Commands::Tui(_)
    ) {
        let logs = log_capture.clone();
        let installed = tga::core::interrupt::install(move || {
            commands::tui::release_screen(&logs);
            tga::collect::phase_progress::cut_short_all();
        });
        if let Err(e) = installed {
            tracing::warn!("a signal will end tga without phase end lines: {e}");
        }
    }

    // Update check: tga has no MCP stdio transport — all other subcommands are
    // human-facing interactive CLI commands where a release notice is
    // appropriate. `config` (#2405, LOW fix from PR #2528 review) is the one
    // exception — the universal credential CLI must be genuinely offline, so
    // `tga config keys list` never triggers a network update-check call. The
    // check is throttled to once per 24 h (on-disk cache) so on a typical run
    // this costs only a sub-millisecond cache file read.
    // #272: `correlate` is the local-only scheduled pass; it makes no network call.
    // #329: `pr-commits` makes no API call; its only network use is a git fetch.
    if !matches!(
        cli.command,
        Commands::Config(_) | Commands::Correlate(_) | Commands::PrCommits(_)
    ) {
        if let Some(info) = trusty_common::update::check_throttled(
            env!("CARGO_PKG_NAME"),
            env!("CARGO_PKG_VERSION"),
        )
        .await
        {
            eprintln!("{}", trusty_common::update::notice(&info));
        }
    }

    // Load configuration (fall back to default if file is missing).
    let config = if cli.config.exists() {
        tracing::info!(path = %cli.config.display(), "loading config");
        Config::load(&cli.config)?
    } else {
        tracing::warn!(
            "config file {} not found, using defaults",
            cli.config.display()
        );
        Config::default()
    };

    // `tga install` does not require an open database — it just writes a
    // config file. Handle it before the DB open call so a missing/locked
    // `tga.db` cannot block bootstrapping a fresh project.
    if let Commands::Install(args) = cli.command {
        return commands::install::run(config, args).await;
    }

    // #2405: the universal `config` command manages inference provider keys and
    // never needs the analytics database — short-circuit before the DB open so
    // `tga config keys …` works even without a `tga.db` present.
    if let Commands::Config(cmd) = cli.command {
        return cmd.run().await;
    }

    // Pre-flight validation for the long-running commands. `--validate-only`
    // exits with status 0 on success or 1 on errors before opening the DB.
    // `--no-validate` skips the check entirely (for CI environments that
    // mount paths dynamically).
    let should_short_circuit = match &cli.command {
        Commands::Analyze(args) => run_validation(&config, args.no_validate, args.validate_only)?,
        Commands::Collect(args) => run_validation(&config, args.no_validate, args.validate_only)?,
        _ => false,
    };
    if should_short_circuit {
        return Ok(());
    }

    // Resolve the effective database path (issues #406, #620):
    //   1. Explicit --database CLI flag wins (absolute path from user).
    //   2. `database:` field in the YAML config, anchored to config dir.
    //   3. Default `tga.db`, anchored to config dir when known; falls back to
    //      cwd-relative only when no config file was loaded.
    //
    // Anchoring to config dir (not cwd) is critical for cron/launchd jobs
    // that run with cwd=/ or some unrelated directory — without anchoring
    // the binary silently opens/creates a ghost db at the wrong path.
    let db_path = cli
        .database
        .or_else(|| config.resolved_database_path())
        .unwrap_or_else(|| database_path::default_path(config.config_dir()));

    // `tga tui` owns its own connections — the UI holds a read connection and
    // each background run opens its own writer — so it is dispatched before the
    // shared open below rather than sharing a `&mut Database` across threads.
    if let Commands::Tui(args) = cli.command {
        return commands::tui::run(config, &db_path, args, log_capture).await;
    }

    // #5218: inspection reads the operator's database as it stands. The shared
    // `Database::open` below CREATES and migrates a missing file, so an
    // inspection routed through it would print a complete, empty, freshly-minted
    // schema and exit 0 for a database the caller cannot read. It is dispatched
    // here instead, through a read-only open that names the cause and fails.
    if let Commands::Inspect(args) = cli.command {
        return commands::inspect::run(&db_path, args);
    }

    // #190: `tga linear stats` is a report over the database as it stands.
    // Routed through the shared open, a wrong path minted an empty, migrated
    // database and printed a zeroed report with exit 0; it opens read-only.
    if let Commands::Linear(LinearSubcommandArgs {
        subcommand: LinearSubcommand::Stats(args),
    }) = &cli.command
    {
        return commands::linear::run_stats_at(&config, &db_path, args);
    }
    // #272: `tga linear match-report` is a report too; same read-only open.
    if let Commands::Linear(LinearSubcommandArgs {
        subcommand: LinearSubcommand::MatchReport(args),
    }) = &cli.command
    {
        return commands::linear::run_match_report_at(&config, &db_path, args);
    }

    // #272: headless correlation for scheduled jobs. A WRITING command: it
    // opens through the migrating `Database::open`, never read-only, but is
    // dispatched before the shared open so a missing file fails instead of
    // being created and reported as zero links.
    if let Commands::Correlate(args) = &cli.command {
        return commands::correlate::run(&db_path, args).map(|_| ());
    }

    // #111: the eval harness reads a database copy through its own read-only
    // open (`--db`) and must never reach the creating, migrating open below.
    if let Commands::Eval(args) = cli.command {
        let config_explicit = {
            use clap::CommandFactory;
            Cli::command()
                .try_get_matches_from(&argv)
                .ok()
                .and_then(|m| m.value_source("config"))
                .is_some_and(|s| s == clap::parser::ValueSource::CommandLine)
        };
        return commands::eval::run(args, config, &cli.config, config_explicit);
    }

    // #5465: `tga profile` opens the database through `ContributorSelector`,
    // which seeds the identity resolver from the same connection the rest of the
    // pipeline reads through — so it is dispatched before the shared open rather
    // than opening the file twice.
    if let Commands::Profile(args) = cli.command {
        return commands::profile::run(config, &db_path, args).await;
    }

    // #189: a `--dry-run` must leave the database file exactly as it found it.
    // `Database::open` creates a missing file, switches it to WAL and runs
    // every pending migration, so only a real run goes through it.
    let mut db = match dry_run_open(&cli.command) {
        DryRunOpen::No => {
            // Open SQLite database (runs migrations on open).
            tracing::info!(path = %db_path.display(), "opening database");
            Database::open(&db_path)?
        }
        // `collect` and `analyze` run a dry run's whole pipeline on an
        // in-memory shadow and never read the real file.
        DryRunOpen::Shadow => Database::open_in_memory()?,
        DryRunOpen::ReadOnly => {
            tracing::info!(path = %db_path.display(), "opening database read-only (--dry-run)");
            Database::open_read_only(&db_path)?
        }
    };

    match cli.command {
        Commands::Author(args) => commands::author::run(config, &db, args)?,
        Commands::Analyze(args) => commands::analyze::run(config, &mut db, args).await?,
        Commands::Collect(args) => commands::collect::run(config, &mut db, args).await?,
        Commands::Classify(args) => commands::classify::run(config, &mut db, args).await?,
        Commands::Report(args) => commands::report::run(config, &db, args)?,
        Commands::PrMetrics(args) => commands::pr_metrics::run(config, &db, args)?,
        Commands::PrCommits(args) => commands::pr_commits::run(config, &db, args)?,
        Commands::Aliases(args) => commands::aliases::run(config, &mut db, args)?,
        Commands::Backfill(args) => commands::backfill::run(config, &mut db, args).await?,
        Commands::Override(args) => commands::override_cmd::run(config, &mut db, args)?,
        Commands::Rules(args) => commands::rules::run(config, &db, args)?,
        // #111: the subcommand enums are `#[non_exhaustive]`, so their matches
        // live in the library (`commands::args`), where they stay exhaustive.
        Commands::Deployments(args) => args.run(config, &mut db).await?,
        Commands::Incidents(args) => args.run(config, &mut db)?,
        Commands::Dora(args) => commands::dora::run(config, &mut db, args)?,
        // #5237: the audit command owns orchestration; `tga::audit::run_full_sweep`
        // owns stage sequencing. Nothing here re-sequences the subcommands.
        Commands::Audit(args) => commands::audit::run(config, &mut db, args).await?,
        Commands::Linear(args) => args.run(config, &mut db).await?,
        Commands::Jira(args) => args.run(config, &mut db).await?,
        // Handled above — match is exhaustive.
        Commands::Tui(_) => unreachable!("tui dispatched above"),
        Commands::Profile(_) => unreachable!("profile dispatched above"),
        Commands::Inspect(_) => unreachable!("inspect dispatched above"),
        Commands::Correlate(_) => unreachable!("correlate dispatched above"),
        Commands::Eval(_) => unreachable!("eval dispatched above"),
        Commands::Install(_) => unreachable!("install dispatched above"),
        Commands::Config(_) => unreachable!("config dispatched above"),
    }

    Ok(())
}
