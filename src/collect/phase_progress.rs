//! Progress lines for the long collect phases that run after the repo walk (#334).
//!
//! Why: on the 12-14 and 12-21 weeklies `tga collect` logged nothing for 36-84
//! minutes after the repo walk, then hit its 120 min timeout. The PR fetch and
//! the reviewer pass were silent, so the slow phase could not be named.
//! What: [`PhaseProgress`] logs one start line, a progress line every N items
//! and at least once per [`HEARTBEAT`], and one end line with the elapsed time.
//! A phase dropped before [`PhaseProgress::finish`] (an early return, or a
//! cancelled future) still logs its end line, as `cut_short`. On a signal
//! `Drop` does not run, so [`cut_short_all`] logs those lines instead.
//! Test: `crate::collect::phase_progress_tests`,
//! `crate::collect::github_pipeline::progress_tests`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tracing::{info, warn, Instrument as _};

/// Longest gap between two progress lines while a phase runs.
pub const HEARTBEAT: Duration = Duration::from_secs(60);

/// How a phase ended, as written to its end line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhaseOutcome {
    /// Every item was attempted and none failed.
    Complete,
    /// Every item was attempted, but some failed or were rate-limited.
    Partial,
    /// The phase stopped before it attempted every item.
    CutShort,
}

impl PhaseOutcome {
    /// The value logged in the end line's `outcome` field.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::CutShort => "cut_short",
        }
    }
}

/// Counters the phase and its heartbeat task both read.
struct Shared {
    phase: &'static str,
    total: usize,
    done: AtomicUsize,
    current: Mutex<String>,
    started: Instant,
}

impl Shared {
    fn done(&self) -> usize {
        self.done.load(Ordering::Relaxed)
    }

    fn current(&self) -> String {
        self.current
            .lock()
            .map(|c| c.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    fn elapsed_s(&self) -> String {
        format!("{:.1}", self.started.elapsed().as_secs_f64())
    }

    fn log_progress(&self, trigger: &'static str) {
        info!(
            phase = self.phase,
            repo = %self.current(),
            done = self.done(),
            total = self.total,
            elapsed_s = %self.elapsed_s(),
            trigger,
            "collect phase progress"
        );
    }

    fn log_end(&self, outcome: PhaseOutcome) {
        if outcome == PhaseOutcome::CutShort {
            warn!(
                phase = self.phase,
                outcome = outcome.as_str(),
                repo = %self.current(),
                done = self.done(),
                total = self.total,
                elapsed_s = %self.elapsed_s(),
                "collect phase ended"
            );
        } else {
            info!(
                phase = self.phase,
                outcome = outcome.as_str(),
                done = self.done(),
                total = self.total,
                elapsed_s = %self.elapsed_s(),
                "collect phase ended"
            );
        }
    }
}

/// Every phase that has logged its start and not yet its end.
struct OpenPhases {
    phases: Vec<Arc<Shared>>,
    /// Set by [`cut_short_all`]: the process is about to exit.
    closing: bool,
}

/// #334: process-wide, because a signal must reach phases on any task.
static OPEN_PHASES: Mutex<OpenPhases> = Mutex::new(OpenPhases {
    phases: Vec::new(),
    closing: false,
});

fn open_phases() -> MutexGuard<'static, OpenPhases> {
    OPEN_PHASES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Log the end of every open phase as `cut_short`, just before the process
/// exits on a signal (#334).
///
/// Why: a signal ends the process without running `Drop`, and phases live on
/// spawned tasks that no caller can reach.
/// What: each open phase logs its end line once, here or in its own `end`. A
/// phase started afterwards logs its start and its cut-short end together.
/// Test: `tests/collect_interrupt.rs`.
pub fn cut_short_all() {
    let mut open = open_phases();
    open.closing = true;
    for phase in open.phases.drain(..) {
        phase.log_end(PhaseOutcome::CutShort);
    }
}

/// One logged collect phase: start line, progress lines, end line.
///
/// Why: #334 — see the module header.
/// What: [`Self::start`] logs `collect phase started` and, inside a tokio
/// runtime, spawns a heartbeat task that logs `collect phase progress` every
/// [`HEARTBEAT`]. [`Self::begin`] names the repository in flight;
/// [`Self::item_done`] counts one item and logs a progress line every
/// `every` items (`0` turns the count lines off; the heartbeat stays).
/// [`Self::finish`] or `Drop` logs `collect phase ended` once and stops the
/// heartbeat. Every method takes `&self`, so concurrent futures can share it.
/// Test: `phase_progress_tests::every_n_items_logs_a_progress_line`,
/// `phase_progress_tests::a_dropped_phase_logs_its_end_as_cut_short`,
/// `phase_progress_tests::the_heartbeat_logs_while_no_item_completes`.
pub struct PhaseProgress {
    shared: Arc<Shared>,
    every: usize,
    heartbeat: Option<tokio::task::JoinHandle<()>>,
}

impl PhaseProgress {
    /// Start `phase` over `total` items with the [`HEARTBEAT`] period.
    pub fn start(phase: &'static str, total: usize, every: u32) -> Self {
        Self::start_with_heartbeat(phase, total, every, HEARTBEAT)
    }

    /// [`Self::start`] with a chosen heartbeat period (a test seam).
    pub fn start_with_heartbeat(
        phase: &'static str,
        total: usize,
        every: u32,
        period: Duration,
    ) -> Self {
        let shared = Arc::new(Shared {
            phase,
            total,
            done: AtomicUsize::new(0),
            current: Mutex::new(String::new()),
            started: Instant::now(),
        });
        {
            // #334: start line and registration are one step for `cut_short_all`.
            let mut open = open_phases();
            info!(phase, total, "collect phase started");
            if open.closing {
                shared.log_end(PhaseOutcome::CutShort);
            } else {
                open.phases.push(Arc::clone(&shared));
            }
        }
        // #334: no runtime means no heartbeat, never a panic.
        let heartbeat = tokio::runtime::Handle::try_current().ok().map(|rt| {
            let s = Arc::clone(&shared);
            rt.spawn(
                async move {
                    let mut tick = tokio::time::interval(period);
                    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    // The first tick fires at once; the start line covers it.
                    tick.tick().await;
                    loop {
                        tick.tick().await;
                        s.log_progress("heartbeat");
                    }
                }
                .in_current_span(),
            )
        });
        Self {
            shared,
            every: every as usize,
            heartbeat,
        }
    }

    /// Name the repository now in flight; progress lines report it.
    pub fn begin(&self, repo: &str) {
        let mut current = self
            .shared
            .current
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        current.clear();
        current.push_str(repo);
    }

    /// Count one finished item; every `every`-th logs a progress line.
    pub fn item_done(&self) {
        let done = self.shared.done.fetch_add(1, Ordering::Relaxed) + 1;
        if self.every > 0 && done.is_multiple_of(self.every) {
            self.shared.log_progress("every_n");
        }
    }

    /// End the phase with `outcome` and log its end line.
    pub fn finish(mut self, outcome: PhaseOutcome) {
        self.end(outcome);
    }

    fn end(&mut self, outcome: PhaseOutcome) {
        if let Some(h) = self.heartbeat.take() {
            h.abort();
        }
        // #334: whoever removes the phase logs its end, so it is logged once.
        // Logging under the lock makes `cut_short_all` wait for a line that
        // another thread is writing.
        let mut open = open_phases();
        if let Some(i) = open
            .phases
            .iter()
            .position(|p| Arc::ptr_eq(p, &self.shared))
        {
            open.phases.remove(i).log_end(outcome);
        }
    }
}

impl Drop for PhaseProgress {
    fn drop(&mut self) {
        // #334: an early return or a cancelled future still logs the end.
        self.end(PhaseOutcome::CutShort);
    }
}
