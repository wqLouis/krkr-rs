//! Real-game frontend: mount an explicit archive list, run the L2 startup
//! sequence through the L4 VM host, and drive the VM frame body together with
//! the L2 engine frame.
//!
//! Loading starts from the base directory plus either an explicit `--archive`
//! list or, when that list is empty, every `*.xp3` found under the base
//! directory. The project path is chosen from that mount input; no folder is
//! scanned for `startup.tjs`. [`GameHost`] is the composition-root
//! counterpart of the empty-scene [`Host`]: it adds the VM host, the mounted
//! game [`Storage`] and the ordered frame body, which it runs inside the
//! engine's frame hook.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use api::fs::FsPath;
use api::input::InputEvent;
use compat::{CompatCtx, CompatError, CompileStats, FrameBody};
use engine::input::InputState;
use engine::jobpool::JobStats;
use engine::storage::{MountOptions, StartupPlan};
use engine::timer::TimerState;
use engine::{FrameTimeSource, GameFrame, PixelTranslation, Storage};
use fs::{FileSystem, list};
use platform::{FramePacing, PlatformError, PlatformEvent};
use vm::{FrameCtx, VmHost};

use crate::audio::AudioOutput;
use crate::startup::{StartupSnapshot, StartupStats};
use crate::{Host, HostError, StepReport};

/// The default wall-clock gap at which a frame logs its breakdown.
///
/// The default matches the audio drain's playback cap
/// (`crate::audio::DEFAULT_MAX_CHUNK_MS`), so the frame that produces the
/// `app.audio: ... exceeds the playback cap ...` warning also produces
/// the attribution line that explains it. A caller that measures a frame
/// budget - a target frame rate, a run that must not miss a deadline - sets
/// its own threshold through [`HostConfig::slow_frame_ms`]; the frame budget
/// of a 30 fps target is 33.3 ms, and a threshold above it hides exactly the
/// frames the budget is about.
pub const DEFAULT_SLOW_FRAME_MS: f64 = 250.0;

/// Errors surfaced while opening or stepping a real game.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum GameError {
    /// Mounting the explicit archive list failed.
    #[error("game: {0}")]
    Mount(#[from] engine::storage::MountError),
    /// A storage probe failed while resolving the startup sequence.
    #[error("game: {0}")]
    Storage(#[from] engine::storage::StorageReadError),
    /// The searched `startup.tjs` failed.
    #[error("startup: {script}: {error}")]
    Startup {
        /// The startup script that failed.
        script: String,
        /// The script error.
        error: String,
    },
    /// No `startup.tjs` (and no `system/Initialize.tjs` fallback) was found.
    #[error("startup: no startup.tjs found")]
    NoStartup,
    /// A render action failed.
    #[error(transparent)]
    Host(#[from] HostError),
    /// The image decode pool could not be started.
    #[error(transparent)]
    DecodePool(#[from] engine::jobpool::JobPoolError),
    /// The storage read pool could not be started.
    #[error(transparent)]
    StoragePool(#[from] engine::storage::StoragePoolError),
    /// The L1 audio device could not be opened or written (typed, never
    /// silent; headless hosts use the null backend instead).
    #[error(transparent)]
    Audio(#[from] PlatformError),
    /// The VM failed to start or run a frame.
    #[error(transparent)]
    Vm(#[from] vm::VmError),
    /// Auto-loading a `.tpm` plugin failed.
    #[error("plugin: {0}")]
    Plugin(#[from] CompatError),
}

/// Per-frame wall-clock costs, in milliseconds, recorded by the frame body.
///
/// The fields are overwritten by each poll's completion hook, so one instance
/// describes exactly one frame. [`FramePhases::body_ms`] is the sum of the five
/// poll phases; the engine's own costs are not part of it.
#[derive(Clone, Copy, Default)]
struct FramePhases {
    sound_ms: f64,
    video_ms: f64,
    async_trigger_ms: f64,
    continuous_handler_ms: f64,
    frame_tail_ms: f64,
    /// The frame tail's parts: the movie step, the paint handlers, the
    /// transition step, the cached layers' composite and the host drains.
    movie_ms: f64,
    paint_ms: f64,
    transition_ms: f64,
    cached_layer_ms: f64,
    frame_drain_ms: f64,
    body_ms: f64,
}

impl FramePhases {
    /// Replaces the recorded cost of one phase and keeps the body sum.
    fn record(field: &mut f64, body_ms: &mut f64, elapsed: Duration) {
        let ms = elapsed.as_secs_f64() * 1000.0;
        *body_ms += ms;
        *field = ms;
    }
}

/// Per-frame wall-clock costs the VM tick records outside the ordered polls.
#[derive(Clone, Copy, Default)]
struct TickPhases {
    /// Event adapter's per-frame setup.
    input_begin_ms: f64,
    /// Adapting and dispatching the frame's platform events to script.
    input_events_ms: f64,
    /// Event adapter's per-frame commit.
    input_end_ms: f64,
    /// The whole `VmHost::tick` call, including the compat context lookup.
    tick_ms: f64,
    /// The script compilation inside the tick, when it was measured.
    ///
    /// The three columns interleave, so the split is measured where the work
    /// happens: the lexer times its own token production, the generator
    /// times the commands the parser drives it with, and the parser's own
    /// time is what the compile holds besides the two.
    front_end: Option<FrontEndPhases>,
}

impl TickPhases {
    /// The input segments' combined cost.
    fn input_ms(&self) -> f64 {
        self.input_begin_ms + self.input_events_ms + self.input_end_ms
    }
}

/// The front end's own phases inside one tick.
///
/// The phases are the breakdown of one cost: the script compilation the tick
/// ran. The total is what the compilation took, and the phases say where the
/// time went.
#[derive(Clone, Copy, Default)]
struct FrontEndPhases {
    /// The whole compile time.
    total_ms: f64,
    /// The lexer's own time.
    lexer_ms: f64,
    /// The parser's own time.
    parser_ms: f64,
    /// The generator's own time.
    generator_ms: f64,
    /// The image build's time.
    image_ms: f64,
}

impl FrontEndPhases {
    /// The time the compile holds besides its four phases.
    fn residual_ms(&self) -> f64 {
        self.total_ms - self.lexer_ms - self.parser_ms - self.generator_ms - self.image_ms
    }
}

/// The front end's cost between two of the VM's snapshots.
///
/// The snapshots are the VM's totals, so the difference is what the compiles
/// between them cost. Every number is measured.
fn front_end_between(before: &CompileStats, after: &CompileStats) -> FrontEndPhases {
    FrontEndPhases {
        total_ms: after.total_ms - before.total_ms,
        lexer_ms: after.lexer_ms - before.lexer_ms,
        parser_ms: after.parser_ms - before.parser_ms,
        generator_ms: after.generator_ms - before.generator_ms,
        image_ms: after.image_ms - before.image_ms,
    }
}

/// The ordered frame-body polls the game host runs each frame (doc 08 §6).
#[derive(Default)]
struct Polls {
    /// The most playback one frame may advance, in milliseconds: the audio
    /// pump's playback cap, forwarded to the movie steps.
    max_step_ms: f64,
    /// Wall-clock cost of each poll in the current frame.
    phases: FramePhases,
    /// Wall-clock cost of the VM tick's non-poll segments.
    tick: TickPhases,
}

impl FrameBody for Polls {
    fn sound_poll(&mut self, ctx: &mut CompatCtx) -> Result<(), CompatError> {
        compat::sound_poll(ctx)
    }

    fn video_poll(&mut self, ctx: &mut CompatCtx) -> Result<(), CompatError> {
        compat::video_advance(ctx, self.max_step_ms)
    }

    fn async_trigger_poll(&mut self, ctx: &mut CompatCtx) -> Result<(), CompatError> {
        compat::async_trigger_poll(ctx)
    }

    fn continuous_handler_poll(&mut self, ctx: &mut CompatCtx) -> Result<(), CompatError> {
        compat::continuous_handler_poll(ctx).map(|_remaining| ())
    }

    #[allow(unsafe_code)]
    fn frame_tail(&mut self, ctx: &mut CompatCtx) -> Result<(), CompatError> {
        let ms = |started: Instant| started.elapsed().as_secs_f64() * 1000.0;
        // The movie frame body advances its overlays and copies the current
        // frame into the layer before the transition step composites it.
        let started = Instant::now();
        compat::movie_poll(ctx, self.max_step_ms)?;
        self.phases.movie_ms = ms(started);
        // The frame body owns the per-frame transition step; the remaining
        // hand-offs are host drains the engine frame consumes after this poll
        // returns.
        let (painted, advanced) =
            compat::advance_transitions_timed(ctx).map_err(CompatError::Engine)?;
        self.phases.paint_ms = painted;
        self.phases.transition_ms = advanced;
        // The script-cached layers composite after the transition step, so a
        // cache that contains a transition takes the frame just blended, and
        // before the engine frame uploads and projects.
        let started = Instant::now();
        compat::refresh_cached_layers(ctx).map_err(CompatError::Engine)?;
        self.phases.cached_layer_ms = ms(started);
        let started = Instant::now();
        // SAFETY: `ctx` is bound to a live engine for the callback.
        let services = unsafe { ctx.services() };
        let _ = compat::take_bring_to_front_requests(services);
        let _ = compat::take_update_requests(services);
        let _ = compat::take_capture_releases(ctx);
        self.phases.frame_drain_ms = ms(started);
        Ok(())
    }

    fn sound_completed(&mut self, elapsed: Duration) {
        FramePhases::record(&mut self.phases.sound_ms, &mut self.phases.body_ms, elapsed);
    }

    fn video_completed(&mut self, elapsed: Duration) {
        FramePhases::record(&mut self.phases.video_ms, &mut self.phases.body_ms, elapsed);
    }

    fn async_trigger_completed(&mut self, elapsed: Duration) {
        FramePhases::record(
            &mut self.phases.async_trigger_ms,
            &mut self.phases.body_ms,
            elapsed,
        );
    }

    fn continuous_handler_completed(&mut self, elapsed: Duration) {
        FramePhases::record(
            &mut self.phases.continuous_handler_ms,
            &mut self.phases.body_ms,
            elapsed,
        );
    }

    fn frame_tail_completed(&mut self, elapsed: Duration) {
        FramePhases::record(
            &mut self.phases.frame_tail_ms,
            &mut self.phases.body_ms,
            elapsed,
        );
    }

    fn input_begin_completed(&mut self, elapsed: Duration) {
        self.tick.input_begin_ms = elapsed.as_secs_f64() * 1000.0;
    }

    fn input_events_completed(&mut self, elapsed: Duration) {
        self.tick.input_events_ms = elapsed.as_secs_f64() * 1000.0;
    }

    fn input_end_completed(&mut self, elapsed: Duration) {
        self.tick.input_end_ms = elapsed.as_secs_f64() * 1000.0;
    }
}

/// The per-frame costs [`FrameAttribution::record`] stores alongside the
/// phases: audio drain, engine frame and total wall clock.
#[derive(Clone, Copy, Default)]
struct FrameCosts {
    /// Audio drain cost.
    audio_ms: f64,
    /// Engine frame cost, excluding the frame hook.
    host_ms: f64,
    /// Whole wall-clock cost.
    total_ms: f64,
}

/// The decode pool's work over one frame.
///
/// The pool's counters are cumulative for the pool's whole life, so a
/// frame's work is the difference between the counters at the end of the
/// frame and the counters at its start. A frame in which the pool ran
/// nothing reports zero.
///
/// A job is counted when it **completes**, so a decode that finishes during
/// the next frame is counted there: the numbers name the pool's own work,
/// not the frame that waited for it.
#[derive(Clone, Copy, Default)]
struct PoolWork {
    /// The number of jobs the pool completed during the frame.
    jobs: u64,
    /// The time the pool spent running them, in milliseconds.
    elapsed_ms: f64,
}

impl PoolWork {
    /// The pool's work over the frame: the difference between the counters
    /// at the end of the frame and the counters at its start.
    ///
    /// The counters are cumulative, so the difference is the frame's own
    /// work. A host with no pool attached reports nothing.
    fn between(before: Option<JobStats>, after: Option<JobStats>) -> Self {
        let (Some(before), Some(after)) = (before, after) else {
            return Self::default();
        };
        Self {
            jobs: after.jobs.saturating_sub(before.jobs),
            elapsed_ms: after.elapsed.saturating_sub(before.elapsed).as_secs_f64() * 1000.0,
        }
    }
}

/// The run's slow-frame reporting budget and what it has spent.
///
/// The budget is a whole-run budget: it is spent by the time the reports
/// take, and a run that has spent it stops reporting and says so once. The
/// threshold is the gap at which a frame is slow enough to report.
#[derive(Clone, Copy, Debug)]
struct SlowReporting {
    /// The wall-clock time the run may spend reporting, or `None` for no
    /// bound.
    budget: Option<Duration>,
    /// The gap at which a frame is reported, in milliseconds.
    threshold_ms: f64,
    /// The wall-clock time the reports have taken so far.
    spent: Duration,
    /// The number of reports emitted so far.
    reports: u64,
    /// Whether the exhaustion note was emitted.
    noted: bool,
}

impl Default for SlowReporting {
    fn default() -> Self {
        Self {
            budget: None,
            threshold_ms: DEFAULT_SLOW_FRAME_MS,
            spent: Duration::ZERO,
            reports: 0,
            noted: false,
        }
    }
}

impl SlowReporting {
    /// Whether the run may still produce a report.
    ///
    /// An unbounded budget always allows a report; a bounded one allows it
    /// while the reports have taken less than the budget.
    fn allows_report(&self) -> bool {
        match self.budget {
            None => true,
            Some(limit) => self.spent < limit,
        }
    }

    /// Charges the time a report took to the budget.
    fn charge(&mut self, elapsed: Duration) {
        self.spent = self.spent.saturating_add(elapsed);
        self.reports = self.reports.saturating_add(1);
    }

    /// The note that says the budget is spent, once.
    ///
    /// The first call returns the note and every call after it returns
    /// `None`, so the run says it once. An unbounded budget has nothing to
    /// say and returns `None` as well.
    fn exhaustion_note(&mut self) -> Option<String> {
        let limit = self.budget?;
        if self.noted {
            return None;
        }
        self.noted = true;
        Some(format!(
            "slow-frame reporting stopped: the reporting budget is spent \
             budget_ms={} reports={}",
            limit.as_millis(),
            self.reports
        ))
    }
}

/// One measured cost of a frame, with the section it belongs to.
///
/// The sections are the ones the frame's measurements come from: the frame
/// body's polls (`phases`), the VM tick (`vm`), the decode pool (`pool`), the
/// engine frame (`host`), the GPU (`gpu`) and the platform's wait (`wait`).
#[derive(Clone, Copy)]
struct MeasuredCost {
    /// The section the cost belongs to.
    section: &'static str,
    /// The cost's name inside its section.
    name: &'static str,
    /// The cost in milliseconds.
    ms: f64,
}

/// The previous frame's measured attribution, kept so a slow gap names the
/// frame it actually spans.
///
/// The gap handed to a step is the interval since the previous step started,
/// so the phase and host costs that explain it belong to the previous frame,
/// not the one running now. One instance holds exactly that previous frame
/// until the next step replaces it.
#[derive(Default)]
struct FrameAttribution {
    /// The previous frame's poll-phase costs.
    phases: FramePhases,
    /// The previous frame's VM-tick costs outside the polls.
    tick: TickPhases,
    /// The previous frame's host step report.
    report: StepReport,
    /// The previous frame's GPU call costs, when the backend reports them.
    timings: Option<render::FrameTimings>,
    /// The previous frame's decode-pool work.
    pool: PoolWork,
    /// The previous frame's audio drain cost.
    audio_ms: f64,
    /// The previous frame's engine frame cost, excluding the frame hook.
    host_ms: f64,
    /// The previous frame's whole wall-clock cost.
    total_ms: f64,
    /// Whether a frame has been attributed yet.
    valid: bool,
}

impl FrameAttribution {
    /// Records the frame that just completed.
    fn record(
        &mut self,
        phases: FramePhases,
        tick: TickPhases,
        report: StepReport,
        timings: Option<render::FrameTimings>,
        pool: PoolWork,
        costs: FrameCosts,
    ) {
        self.phases = phases;
        self.tick = tick;
        self.report = report;
        self.timings = timings;
        self.pool = pool;
        self.audio_ms = costs.audio_ms;
        self.host_ms = costs.host_ms;
        self.total_ms = costs.total_ms;
        self.valid = true;
    }

    /// Whether the gap reaches the slow-frame threshold and a previous frame
    /// exists to explain it.
    fn is_slow(&self, gap_ms: f64, threshold_ms: f64) -> bool {
        self.valid && gap_ms >= threshold_ms
    }

    /// The VM tick the polls and the input segments do not cover.
    ///
    /// The script compilation the tick ran is not part of the residual: the
    /// front end's cost is a cost of its own, and the phases below it are
    /// its breakdown.
    fn tick_residual(&self) -> f64 {
        self.tick.tick_ms - self.tick.input_ms() - self.phases.body_ms - self.front_end_ms()
    }

    /// The script compilation the tick ran, when it was measured.
    fn front_end_ms(&self) -> f64 {
        self.tick
            .front_end
            .map_or(0.0, |front_end| front_end.total_ms)
    }

    /// The engine frame the sync, the project and the render do not cover.
    fn host_residual(&self) -> f64 {
        self.host_ms - self.report.sync_ms - self.report.project_ms - self.report.render_ms
    }

    /// The gap neither the frame nor the platform's wait covers.
    fn unaccounted(&self, gap_ms: f64, pacing: FramePacing) -> f64 {
        gap_ms - self.total_ms - pacing.poll_ms
    }

    /// Formats the slow-frame report for `gap_ms`.
    ///
    /// One record answers what caused the slow frame. The header names the
    /// frame, whether it reached the surface, the gap it spans and the
    /// dominant cost; the costs follow, ranked largest first and labelled
    /// with the section they belong to; the residuals and the totals close
    /// it. Every line carries `key=value` pairs, so the report is read by a
    /// person and parsed by a tool alike.
    ///
    /// The named phases and host/GPU costs are the previous frame's, because
    /// the gap spans it, and `presented` says whether that frame reached the
    /// surface: an acquisition timeout appears as `presented=false` with the
    /// wait in `acquire`. `platform_wait_ms` and `input` are this step's
    /// measurement; `unaccounted_ms` is `gap - previous total - platform
    /// wait`, so a non-zero value is loop overhead or a stall outside both
    /// the frame and the event poll. `tick_residual_ms` is the VM tick not
    /// covered by the input segments and the five polls; `host_residual_ms`
    /// is the engine frame not covered by sync/project/render. `pool_jobs`
    /// and the pool's `elapsed` cost are the decode pool's own work over the
    /// frame: the jobs it completed and the time they took, so a frame that
    /// waited for decodes is told apart from a frame that ran script.
    ///
    /// The costs are the parts that do not overlap: the five polls, the
    /// input segments, the tick's residual, the pool's own work, the engine
    /// frame's parts, the GPU calls, the input dispatch and the gap the
    /// frame and the wait leave unaccounted. The totals name the sums those
    /// parts add up to.
    ///
    /// The report is one string: the log prefixes it with the subsystem and
    /// carries it as one entry.
    fn slow_frame_report(&self, gap_ms: f64, pacing: FramePacing) -> String {
        let timings = self.timings.unwrap_or_default();
        let mut costs = vec![
            MeasuredCost {
                section: "phases",
                name: "sound",
                ms: self.phases.sound_ms,
            },
            MeasuredCost {
                section: "phases",
                name: "video",
                ms: self.phases.video_ms,
            },
            MeasuredCost {
                section: "phases",
                name: "async",
                ms: self.phases.async_trigger_ms,
            },
            MeasuredCost {
                section: "phases",
                name: "continuous",
                ms: self.phases.continuous_handler_ms,
            },
            MeasuredCost {
                section: "phases",
                name: "frame_tail",
                ms: self.phases.frame_tail_ms,
            },
            MeasuredCost {
                section: "tail",
                name: "movie",
                ms: self.phases.movie_ms,
            },
            MeasuredCost {
                section: "tail",
                name: "paint",
                ms: self.phases.paint_ms,
            },
            MeasuredCost {
                section: "tail",
                name: "transition",
                ms: self.phases.transition_ms,
            },
            MeasuredCost {
                section: "tail",
                name: "cached_layer",
                ms: self.phases.cached_layer_ms,
            },
            MeasuredCost {
                section: "tail",
                name: "drains",
                ms: self.phases.frame_drain_ms,
            },
            MeasuredCost {
                section: "vm",
                name: "input_begin",
                ms: self.tick.input_begin_ms,
            },
            MeasuredCost {
                section: "vm",
                name: "input_events",
                ms: self.tick.input_events_ms,
            },
            MeasuredCost {
                section: "vm",
                name: "input_end",
                ms: self.tick.input_end_ms,
            },
            MeasuredCost {
                section: "vm",
                name: "tick_residual",
                ms: self.tick_residual(),
            },
            MeasuredCost {
                section: "pool",
                name: "elapsed",
                ms: self.pool.elapsed_ms,
            },
            MeasuredCost {
                section: "host",
                name: "audio",
                ms: self.audio_ms,
            },
            MeasuredCost {
                section: "host",
                name: "sync_upload",
                ms: self.report.upload_ms,
            },
            MeasuredCost {
                section: "host",
                name: "sync_prune",
                ms: self.report.prune_ms,
            },
            MeasuredCost {
                section: "host",
                name: "project",
                ms: self.report.project_ms,
            },
            MeasuredCost {
                section: "host",
                name: "render",
                ms: self.report.render_ms,
            },
            MeasuredCost {
                section: "host",
                name: "host_residual",
                ms: self.host_residual(),
            },
            MeasuredCost {
                section: "gpu",
                name: "acquire",
                ms: timings.acquire_ms,
            },
            MeasuredCost {
                section: "gpu",
                name: "present",
                ms: timings.present_ms,
            },
            MeasuredCost {
                section: "gpu",
                name: "submit",
                ms: timings.submit_ms,
            },
            MeasuredCost {
                section: "gpu",
                name: "recreate",
                ms: timings.recreate_ms,
            },
            MeasuredCost {
                section: "gpu",
                name: "fence_wait",
                ms: timings.fence_wait_ms,
            },
            MeasuredCost {
                section: "wait",
                name: "input",
                ms: pacing.input_ms,
            },
            MeasuredCost {
                section: "wait",
                name: "unaccounted",
                ms: self.unaccounted(gap_ms, pacing),
            },
        ];
        // The script compilation is one cost of the tick: the phases below it
        // are its breakdown, not costs of their own.
        if let Some(front_end) = self.tick.front_end {
            costs.push(MeasuredCost {
                section: "vm",
                name: "front_end",
                ms: front_end.total_ms,
            });
        }
        // The largest cost leads, so the report names the dominant cost
        // without the reader comparing the numbers.
        costs.sort_by(|left, right| right.ms.total_cmp(&left.ms));
        let mut out = format!(
            "slow frame={} presented={} gap_ms={gap_ms:.1}",
            self.report.frame_index, self.report.presented
        );
        if let Some(dominant) = costs.first() {
            out.push_str(&format!(
                " dominant={}.{} dominant_ms={:.1}",
                dominant.section, dominant.name, dominant.ms
            ));
        }
        out.push('\n');
        for cost in costs.iter() {
            out.push_str(&format!(
                "  cost {}.{}={:.1}\n",
                cost.section, cost.name, cost.ms
            ));
        }
        // The front end's phases are the breakdown of the one cost the VM
        // section holds for the script compilation.
        if let Some(front_end) = self.tick.front_end {
            out.push_str(&format!(
                "  front_end lexer_ms={:.1} parser_ms={:.1} generator_ms={:.1} \
                 image_ms={:.1} residual_ms={:.1} total_ms={:.1}\n",
                front_end.lexer_ms,
                front_end.parser_ms,
                front_end.generator_ms,
                front_end.image_ms,
                front_end.residual_ms(),
                front_end.total_ms
            ));
        }
        // The upload's steps are the breakdown of the one cost the host
        // section holds for the frame's texture uploads.
        if let Some(upload) = self.report.upload_timings {
            out.push_str(&format!(
                "  upload create_ms={:.1} stage_ms={:.1} submit_ms={:.1} wait_ms={:.1}\n",
                upload.create_ms, upload.stage_ms, upload.submit_ms, upload.wait_ms
            ));
        }
        out.push_str(&format!(
            "  residual tick_residual_ms={:.1} host_residual_ms={:.1} \
             unaccounted_ms={:.1} pool_jobs={}\n",
            self.tick_residual(),
            self.host_residual(),
            self.unaccounted(gap_ms, pacing),
            self.pool.jobs
        ));
        out.push_str(&format!(
            "  total body_ms={:.1} tick_ms={:.1} host_sync_ms={:.1} \
             host_total_ms={:.1} total_ms={:.1} platform_wait_ms={:.1}",
            self.phases.body_ms,
            self.tick.tick_ms,
            self.report.sync_ms,
            self.host_ms,
            self.total_ms,
            pacing.poll_ms
        ));
        out
    }
}

/// The VM's own analysis of the compiles it has done.
///
/// The report is the slow-frame report's shape: the counts, the dominant
/// phase, the phases ranked largest first, and the residual that closes it.
/// Every number is measured; nothing here is estimated.
pub fn vm_report(stats: &CompileStats) -> String {
    let mut phases = [
        ("lexer", stats.lexer_ms),
        ("parser", stats.parser_ms),
        ("generator", stats.generator_ms),
        ("image", stats.image_ms),
    ];
    phases.sort_by(|left, right| right.1.total_cmp(&left.1));
    let residual =
        stats.total_ms - stats.lexer_ms - stats.parser_ms - stats.generator_ms - stats.image_ms;
    let mut out = format!(
        "app.vm: compiles={} code_units={} bytes={} total_ms={:.1}",
        stats.compiles, stats.code_units, stats.bytes, stats.total_ms
    );
    if let Some((name, ms)) = phases.first() {
        out.push_str(&format!(" dominant={name} dominant_ms={ms:.1}"));
    }
    out.push('\n');
    for (name, ms) in phases.iter() {
        out.push_str(&format!("  cost {name}={ms:.1}\n"));
    }
    out.push_str(&format!("  residual residual_ms={residual:.1}"));
    out
}

/// A running game: the L4 VM host bound to the engine's scene and timer, and
/// the mounted game storage.
///
/// Field order is load-bearing. `audio` is declared first so the L1 device is
/// stopped (its state drop stops the stream) **before** the VM dies; the VM
/// then holds raw pointers to the [`Storage`] and to the
/// [`Scene`](engine::Scene), [`TimerState`] and [`InputState`] behind it, so
/// `vm` is declared before its targets, and the [`Host`] is boxed so its
/// address (and thus the engine's) is stable across the move into this
/// struct.
pub struct GameHost {
    /// The L1 audio device drained to the L3 mixer once per frame; dropped
    /// first, so the stream stops before the engine tears down.
    audio: AudioOutput,
    /// The L4 VM host, bound to `storage` and the engine services.
    vm: VmHost,
    /// The mounted game archives, read by the `Storages` natives.
    storage: Box<Storage>,
    /// The L2 engine host, boxed so the scene, timer, input and clock
    /// addresses the compatibility layer holds stay stable.
    host: Box<Host>,
    /// The ordered frame body.
    polls: Polls,
    /// Wall-clock instant the open sequence started.
    open_start: Instant,
    /// The previous frame's measured attribution, reported when the next gap
    /// is slow.
    last_frame: FrameAttribution,
    /// The run's slow-frame reporting budget and what it has spent.
    reporting: SlowReporting,
    /// Whether the first frame's timing has been logged.
    first_frame_logged: bool,
}

/// The engine's frame hook for a running game: the VM tick, the audio drain it
/// feeds, and the ordered polls.
///
/// [`Engine::run`](engine::Engine::run) calls it after firing the due timers
/// and before projecting and drawing, so the scene the VM left behind is the
/// one the frame presents.
struct VmHook<'a> {
    /// The VM host whose frame body runs.
    vm: &'a mut VmHost,
    /// The audio device drained from the mixer after the VM tick.
    audio: &'a mut AudioOutput,
    /// Platform events delivered to script this frame.
    events: &'a [PlatformEvent],
    /// The presentation the frame started with, which maps input positions
    /// from device pixels into VM pixels.
    translation: Option<PixelTranslation>,
    /// The ordered frame body and its per-frame cost record.
    polls: &'a mut Polls,
    /// Wall-clock cost of the whole hook, in milliseconds.
    hook_ms: f64,
    /// Wall-clock cost of the audio drain, in milliseconds.
    audio_ms: f64,
}

impl GameFrame for VmHook<'_> {
    // The frame's clock and delta are L2's: the polls that need the time read
    // the attached clock, so this hook takes only the delta its audio pump
    // needs.
    fn before_render(&mut self, _now_ms: u64, dt_ms: f64) -> Result<(), String> {
        eprintln!("DEBUG VmHook::before_render now={_now_ms} dt={dt_ms}");
        let hook_started = Instant::now();
        // A movie's picture advances by the same bound the audio pump puts on
        // one frame's playback, so a long frame leaves the picture and the
        // sound equally far behind.
        self.polls.max_step_ms = self.audio.max_chunk_ms();
        // Pointer and touch positions arrive in device pixels while the scene's
        // hit-testing is in VM pixels, so those events are mapped back before
        // the VM sees them. Without a mapping, or at an identity mapping, the
        // events pass through untouched.
        let translation = self
            .translation
            .filter(|translation| !translation.is_identity());
        let source = self.events;
        let translated = translation.map(|translation| {
            source
                .iter()
                .map(|event| translate_event(Some(translation), event))
                .collect::<Vec<PlatformEvent>>()
        });
        let events: &[PlatformEvent] = translated.as_deref().unwrap_or(source);
        let frame = FrameCtx {
            body: &mut *self.polls,
            events,
        };
        let vm_started = Instant::now();
        // The script compilation inside the tick: the VM's own totals before
        // and after it. The measurement is off unless the run asked for it.
        let before = compat::compile_stats_enabled().then(compat::compile_stats);
        self.vm.tick(frame).map_err(|error| error.to_string())?;
        self.polls.tick.tick_ms = vm_started.elapsed().as_secs_f64() * 1000.0;
        self.polls.tick.front_end =
            before.map(|before| front_end_between(&before, &compat::compile_stats()));
        let audio_started = Instant::now();
        self.audio
            .pump(self.vm, dt_ms)
            .map_err(|error| error.to_string())?;
        self.audio_ms = audio_started.elapsed().as_secs_f64() * 1000.0;
        self.hook_ms = hook_started.elapsed().as_secs_f64() * 1000.0;
        Ok(())
    }

    fn after_project(&mut self, drawn_layers: &[u32]) -> Result<(), String> {
        eprintln!("DEBUG VmHook::after_project drawn={drawn_layers:?}");
        let ctx = self.vm.compat().ctx().map_err(|error| error.to_string())?;
        compat::advance_self_updating_transitions(&ctx, drawn_layers)?;
        compat::refresh_cached_layers(&ctx)?;
        Ok(())
    }
}

/// Maps the position-carrying events of one frame from device pixels into VM
/// pixels.
///
/// Only the pointer position and a touch contact carry a coordinate; button,
/// wheel, key, text, focus and resize events mean the same in both spaces and
/// are returned unchanged, as is every event without a mapping.
fn translate_event(translation: Option<PixelTranslation>, event: &PlatformEvent) -> PlatformEvent {
    let Some(translation) = translation else {
        return event.clone();
    };
    match event {
        PlatformEvent::Input(InputEvent::PointerMoved { x, y }) => {
            let (x, y) = translation.to_vm_point((*x, *y));
            PlatformEvent::Input(InputEvent::PointerMoved { x, y })
        }
        PlatformEvent::Input(InputEvent::Touch { id, phase, x, y }) => {
            let (x, y) = translation.to_vm_point((*x, *y));
            PlatformEvent::Input(InputEvent::Touch {
                id: *id,
                phase: *phase,
                x,
                y,
            })
        }
        other => other.clone(),
    }
}

impl Drop for GameHost {
    fn drop(&mut self) {
        // The image write of a name is deferred, so a run that ends while a
        // write is in flight would leave the file unwritten, where the file
        // is written before the save returns. The write is waited for here.
        let Ok(ctx) = self.vm.compat().ctx() else {
            return;
        };
        if let Err(error) = compat::flush_pending_writes(&ctx) {
            log::warn!("app.frame: an image write did not land: {error}");
        }
    }
}

impl GameHost {
    /// Mounts `archives` in order (later archives win), binds the VM to the
    /// engine's scene and timer, to the L2 input state and to the storage,
    /// installs the L1 codec seams, and runs the L2 startup sequence.
    ///
    /// `base_dir` is the mount root: the archives are discovered under it and
    /// a relative archive path resolves against it. The disk namespace and
    /// the app-path scripts (`patch.tjs`, `AfterStartup.tjs`) are rooted at
    /// the *project directory*: for a directory launch the folder the project
    /// archive lives in, for an explicit list the base directory itself.
    /// Every mounted archive keeps its file open and is
    /// read positionally per entry; use [`Self::open_with_preload`] to hold
    /// the archives in memory instead.
    ///
    /// The project path is chosen from the mount input: for a directory launch
    /// the conventional `data.xp3` when it mounted, else the archive holding
    /// the boot scripts, else the base directory itself; for an explicit list
    /// the archive holding the boot scripts, else the first named archive. A
    /// relative `Storages.addAutoPath("system/")` therefore scopes to that
    /// archive rather than to the folder.
    ///
    /// # Errors
    ///
    /// Returns [`GameError`] when the audio device cannot be opened (typed,
    /// headless hosts use the null backend and cannot fail here), when
    /// an archive cannot be mounted, the VM cannot be created, or the startup
    /// sequence fails.
    pub fn open(host: Host, archives: Vec<PathBuf>, base_dir: PathBuf) -> Result<Self, GameError> {
        Self::open_with_preload(host, archives, base_dir, false)
    }

    /// Like [`Self::open`], but reads every mounted archive into memory in the
    /// background when `preload_archives` is set.
    ///
    /// The resident-memory cost is the sum of the mounted archives' sizes and
    /// there is no cap; the mount order and precedence are unchanged, and the
    /// mount does not wait for the archive's bytes. See
    /// [`engine::storage::MountOptions`].
    ///
    /// # Errors
    ///
    /// As [`Self::open`], plus a typed error when a preloaded archive is
    /// larger than this platform can address in one buffer.
    #[allow(unsafe_code)]
    pub fn open_with_preload(
        host: Host,
        archives: Vec<PathBuf>,
        base_dir: PathBuf,
        preload_archives: bool,
    ) -> Result<Self, GameError> {
        let open_start = Instant::now();
        let stats = StartupStats::new();
        // L1 audio first: a windowed host opens the real device and fails
        // fast if none exists; a headless host gets the null backend.
        let audio = AudioOutput::open(host.is_headless())?;
        let mut host = Box::new(host);
        // The pose the motion player draws lives on the backend, so the
        // scene asks the engine to read it back when a script reads the
        // pixels of a layer that shows a pose.
        install_pose_sync(&mut host);
        let fs = FileSystem::host(base_dir.clone());
        // A directory-only launch (no explicit `--archive`) mounts every
        // `*.xp3` found under the base directory
        // (`engine::storage::discover_archives`), so the CLI and the Android
        // launcher can take the game folder instead of each archive. A
        // scanned archive that cannot be read is skipped with a warning; an
        // explicitly requested one is a typed error.
        let mount_started = Instant::now();
        let mut storage = Box::new(if archives.is_empty() {
            let discovered = engine::storage::discover_archives(&fs, &base_dir)?;
            let mut storage = Storage::mount_discovered_archives_with(
                fs,
                &base_dir,
                &discovered,
                MountOptions { preload_archives },
            )?;
            // A directory launch names no archive, so the project path is
            // reconstructed from what the folder holds (`directory_project`).
            // Only an archive that mounted can be the project: the project
            // archive is opened on demand for a relative lookup, so one that
            // failed to mount cannot serve a file.
            let project = directory_project(
                &base_dir,
                &discovered,
                |path| boot_script_count(&storage, path),
                |path| {
                    let mounted = resolved_archive_path(&storage, path);
                    storage
                        .archive_paths()
                        .any(|archive| archive == mounted.as_path())
                },
            );
            storage.set_project(&project);
            // The project directory is the folder the project archive lives
            // in: the disk namespace and the app-path scripts (`patch.tjs`,
            // `AfterStartup.tjs`) are rooted there, so a launch whose base
            // directory is the *parent* of the game folder still reaches the
            // game's own loose files.
            storage.set_app_dir(project_app_dir(&base_dir, &project));
            storage
        } else {
            let mut storage = Storage::mount_archives_with(
                fs,
                &base_dir,
                &archives,
                MountOptions { preload_archives },
            )?;
            // The list is the launcher's own choice of archives; the project
            // is the data archive — the one that holds the boot scripts — else
            // the first named.
            let project = explicit_project(&base_dir, &archives, |path| {
                boot_script_count(&storage, path)
            });
            storage.set_project(&project);
            // The launcher's own directory is the project directory: the
            // command line named it, and it is the parent of the first named
            // archive when the command line named none.
            storage.set_app_dir(&base_dir);
            storage
        });
        let mount_time = mount_started.elapsed();
        // The storage read pool: the worker pool the entry reads run on. The
        // engine drains it every frame and the storage schedules the reads
        // on it, so the raw read and the archive decompression happen off the
        // frame thread.
        let storage_pool = host
            .engine_mut()
            .install_storage_reader(
                std::sync::Arc::new(engine::storage::FileSystemReader),
                engine::storage::StoragePoolConfig::default(),
            )
            .map_err(GameError::StoragePool)?;
        storage.read_pool = Some(storage_pool);
        let scene_ptr = host.scene_mut() as *mut engine::Scene;
        let storage_ptr = storage.as_ref() as *const Storage as *mut Storage;
        let timer_ptr = host.engine_mut().timer_mut() as *mut TimerState;
        let input_ptr = host.engine_mut().input_mut() as *mut InputState;
        // The frame clock: the tick count the script reads is the clock the
        // frame advances, so the game and its timers share one clock.
        let clock_ptr = host.engine_mut().clock_mut() as *mut engine::FrameClock;
        // The image decode pool: the bottom decoder it drives, installed
        // before the binding so the natives can submit decodes. The pool
        // must not be replaced while the binding is installed: the natives
        // hold the address the host attaches here.
        let media = media::Media::new();
        crate::install_image_decoder(host.engine_mut(), &media).map_err(GameError::DecodePool)?;
        let pool_ptr = host
            .engine_mut()
            .decode_pool_mut()
            .map_or(std::ptr::null_mut(), |pool| pool as *mut engine::DecodePool);
        // The clock source the caller paces the frames from: the tick count
        // reads it on demand, so a script sees the time move inside a frame.
        // A host that attached none reports the frame clock.
        let frame_time_ptr = host.frame_time_source();
        // The text service: the registered faces, the shaping database and
        // the per-character caches. The engine owns it, so every text
        // consumer reaches the same faces.
        let text_ptr = host.engine_mut().text_mut() as *mut engine::text::TextEngine;
        // SAFETY: `storage` and `host` are declared after `vm` in the returned
        // struct and therefore outlive it; the boxed `host` keeps the engine's
        // scene, timer, input and clock addresses stable, and nothing else
        // aliases any of them while the binding is installed. Attaching before
        // the compat surface is installed lets a registration-time service
        // read (the `xp3filter` `xp3filter.tjs` read) see the mounted
        // archives.
        let vm = VmHost::with_default_services(|services| unsafe {
            services.attach_scene(scene_ptr);
            services.attach_storage(storage_ptr);
            services.attach_timer(timer_ptr);
            services.attach_input(input_ptr);
            services.attach_clock(clock_ptr);
            services.attach_decode_pool(pool_ptr);
            services.attach_text(text_ptr);
            if let Some(source) = frame_time_ptr {
                services.attach_frame_time(source);
            }
        })?;

        // Install the seams the compat natives compose: the L1 codecs and the
        // emulated Windows host facts. The codecs clone their backend, so
        // the `media` local may drop here.
        crate::install_audio_decoder_metered(vm.compat(), &media, &stats);
        crate::install_image_codec_metered(vm.compat(), &media, &storage, &stats);
        // `fontdb`'s own system-font scan excludes Android, so the host's font
        // directories are supplied here, before a startup script can resolve a
        // face.
        vm.compat()
            .set_system_font_dirs(platform::system_font_dirs());
        // The host's font role is selected, not installed: the text service
        // resolves it on its first use, so a game that asks about no font
        // never scans the host's faces.
        host.engine_mut().text_mut().set_host_faces(
            platform::default_font_families()
                .iter()
                .copied()
                .map(str::to_string)
                .collect(),
        );
        // SAFETY: `storage` is declared after `vm` in the returned struct, so
        // it outlives the compat host that holds the installed source.
        unsafe { crate::install_video_source_metered(vm.compat(), &media, &storage, &stats) }
            .map_err(vm::VmError::from)?;
        crate::install_window_ex_facts(vm.compat(), host.surface_size());
        // The clipboard is inert: `hasFormat` is false, `asText` reads void,
        // and a write is a no-op. Installing the emulated backend keeps every
        // `Clipboard` member from raising the missing-backend error in
        // production.
        vm.compat()
            .set_clipboard_backend((|_format| false, || None, |_text| {}));

        // `.tpm` plugins in the exe/system/plugin folders are loaded before the
        // startup scripts run. The composition root enumerates with the L1 file
        // system and compat links the ordered names.
        let tpm_plugins = discover_tpm_plugins(&FileSystem::host(base_dir.clone()), &base_dir);
        if !tpm_plugins.is_empty() {
            let mut ctx = vm.compat().ctx()?;
            vm.compat().registry().autoload(&tpm_plugins, &mut ctx)?;
        }

        let plan = storage.startup_plan()?;
        let startup_started = Instant::now();
        // Complete the deferred, service-dependent half of plugin
        // registration before the startup scripts run; a read failure stops
        // the open instead of running unfiltered.
        vm.compat().activate_deferred_plugins()?;
        vm.compat().begin_native_timing();
        let startup_result = run_startup(&vm, &storage, &plan, &stats);
        vm.compat().end_native_timing();
        startup_result?;
        let startup_time = startup_started.elapsed();
        log_startup(
            &storage,
            &stats,
            host.engine().job_stats(),
            mount_time,
            startup_time,
        );
        Ok(Self {
            audio,
            vm,
            storage,
            host,
            polls: Polls::default(),
            open_start,
            last_frame: FrameAttribution::default(),
            reporting: SlowReporting::default(),
            first_frame_logged: false,
        })
    }

    /// Bounds the wall-clock time the run may spend producing slow-frame
    /// reports.
    ///
    /// The budget is a whole-run budget: it is spent by the time the reports
    /// take, and a run that has spent it stops reporting and says so once. A
    /// budget of zero reports no slow frame at all, and `None` leaves the
    /// reports unbounded.
    pub fn with_slow_report_budget(mut self, budget: Option<Duration>) -> Self {
        self.reporting.budget = budget;
        self
    }

    /// The gap at which a frame is reported, in milliseconds.
    ///
    /// The default is [`DEFAULT_SLOW_FRAME_MS`]. A caller that measures a
    /// frame budget sets its own: the budget of a 30 fps target is 33.3 ms,
    /// and the default threshold hides exactly the frames such a budget is
    /// about.
    pub fn with_slow_frame_threshold(mut self, threshold_ms: f64) -> Self {
        self.reporting.threshold_ms = threshold_ms;
        self
    }

    /// The L2 engine host.
    pub fn host(&self) -> &Host {
        &self.host
    }

    /// The L2 engine host, mutably (the platform loop resizes it).
    pub fn host_mut(&mut self) -> &mut Host {
        &mut self.host
    }

    /// The mounted game storage (the VM reads it through the `Storages`
    /// natives).
    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    /// The layer system the VM mutates.
    pub fn scene(&self) -> &engine::Scene {
        self.host.scene()
    }

    /// The L4 VM host bound to the scene and storage.
    pub fn vm(&self) -> &VmHost {
        &self.vm
    }

    /// Runs one frame: the engine frame with the VM frame body (events, polls,
    /// transitions) as its upward hook, then the projection and the draw.
    ///
    /// The engine fires the due timers before the hook and projects and draws
    /// after it, so the scene the VM left behind is the frame that presents.
    /// The L1 audio drain runs inside the hook, right after `tick`: a
    /// dt-derived chunk of the mixer is rendered through
    /// `compat::sound_render` (which advances the mixer by the frames it
    /// produces) and written to the device (policy documented in the `audio`
    /// module).
    ///
    /// # Errors
    ///
    /// Returns [`GameError`] when the VM frame body fails, when the audio
    /// pump cannot reach the bound compat context or the device rejects a
    /// write, or when a render action fails.
    ///
    /// Returns the engine [`StepReport`] so a headless run can print the draw
    /// counters (they exist on the null backend only, see [`StepReport::stats`]);
    /// the windowed loop ignores them.
    pub fn step(
        &mut self,
        clock: &dyn FrameTimeSource,
        events: &[PlatformEvent],
    ) -> Result<StepReport, GameError> {
        self.step_with_pacing(clock, events, FramePacing::default())
    }

    /// Runs one frame exactly like [`Self::step`], but attributes a slow gap
    /// with the platform loop's own `pacing` measurement.
    ///
    /// The line a slow gap produces names the **previous** frame: the gap is
    /// the interval since that frame started, so its phases and host/GPU
    /// costs are what explain the gap, while the newly-finished frame's own
    /// costs are reported by the next slow line. `platform_wait` and `input`
    /// are this step's wait, and `unaccounted` closes the budget.
    ///
    /// A slow gap is reported twice: once as a `warn` summary, and once as a
    /// `debug` entry that breaks the frame's costs down, ranked, so the
    /// dominant cost is named. Both are charged to the run's reporting
    /// budget.
    ///
    /// # Errors
    ///
    /// As [`Self::step`].
    pub fn step_with_pacing(
        &mut self,
        clock: &dyn FrameTimeSource,
        events: &[PlatformEvent],
        pacing: FramePacing,
    ) -> Result<StepReport, GameError> {
        let dt = clock.elapsed_ms().max(0.0);
        // The gap spans the last frame; attribute it before the step overwrites
        // the stored frame.
        self.report_slow_frame(dt, pacing);
        self.polls.phases = FramePhases::default();
        self.polls.tick = TickPhases::default();
        // Input is mapped with the presentation captured as the frame starts;
        // the engine refits after the hook, so a window size the VM changes
        // during the hook applies to this frame's drawing and to the next
        // frame's input.
        let translation = self.host.engine().translation();

        // The decode pool's counters are cumulative for the pool's whole
        // life, so the frame's own work is the difference between the
        // counters at its start and at its end.
        let pool_before = self.host.engine().job_stats();

        let step_started = Instant::now();
        let (report, hook_ms, audio_ms) = {
            let mut hook = VmHook {
                vm: &mut self.vm,
                audio: &mut self.audio,
                events,
                translation,
                polls: &mut self.polls,
                hook_ms: 0.0,
                audio_ms: 0.0,
            };
            let report = self.host.step_with_frame(clock, &mut hook)?;
            (report, hook.hook_ms, hook.audio_ms)
        };
        let total_ms = step_started.elapsed().as_secs_f64() * 1000.0;
        // The engine frame's own cost: the whole step minus the upward hook it
        // ran (the VM tick and the audio drain are attributed separately).
        let host_ms = total_ms - hook_ms;

        self.last_frame.record(
            self.polls.phases,
            self.polls.tick,
            report,
            self.host.last_frame_timings(),
            PoolWork::between(pool_before, self.host.engine().job_stats()),
            FrameCosts {
                audio_ms,
                host_ms,
                total_ms,
            },
        );

        if !self.first_frame_logged {
            self.first_frame_logged = true;
            log::info!(
                "app.startup: first frame after open frame_ms={:.1}",
                self.open_start.elapsed().as_secs_f64() * 1000.0
            );
        }
        Ok(report)
    }

    /// Reports the slow gap the previous frame explains.
    ///
    /// The gap spans the previous frame, so the report names that frame's
    /// costs; `platform_wait` and `input` are this step's own.
    ///
    /// The summary is one `warn` line and the breakdown beside it is one
    /// `debug` entry. Both are charged to the run's reporting budget: the
    /// budget is spent by the time the reporting takes, and a run that has
    /// spent it stops reporting and says so once. The note is emitted after
    /// the budget is spent and is not charged to it.
    fn report_slow_frame(&mut self, gap_ms: f64, pacing: FramePacing) {
        if !self.last_frame.is_slow(gap_ms, self.reporting.threshold_ms) {
            return;
        }
        if !self.reporting.allows_report() {
            if let Some(note) = self.reporting.exhaustion_note() {
                log::warn!("app.frame: {note}");
            }
            return;
        }
        let started = Instant::now();
        log::warn!(
            "app.frame: {}",
            self.last_frame.slow_frame_report(gap_ms, pacing)
        );
        self.reporting.charge(started.elapsed());
    }
}

/// Logs the start-up phase aggregates once, at `info`.
///
/// `mount_time` covers the archive mount and the XP3 index parse (the index
/// is parsed inside the mount call), `entries` is the summed index entry
/// count and `bytes` the summed archive size. `stats` carries the decode and
/// script counters the installed seams recorded while the startup scripts
/// ran.
fn log_startup(
    storage: &Storage,
    stats: &StartupStats,
    deferred: Option<JobStats>,
    mount_time: Duration,
    startup_time: Duration,
) {
    let mut entries: usize = 0;
    let mut bytes: u64 = 0;
    storage.for_each_archive(|path, archive| {
        entries = entries.saturating_add(archive.len());
        match fs::stat(storage.file_system(), &FsPath::host(path)) {
            Ok(stat) => bytes = bytes.saturating_add(stat.size),
            Err(error) => {
                // The archive is named, not located: a record never carries a
                // path into the game's own directory.
                let name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                log::warn!("app.startup: cannot size archive {name}: {error}");
            }
        }
    });
    let mut snapshot: StartupSnapshot = stats.snapshot();
    if let Some(deferred) = deferred {
        // The pool's jobs are the deferred decodes; the startup's own
        // counter holds the synchronous ones.
        snapshot.images_decoded = snapshot.images_decoded.saturating_add(deferred.jobs);
        snapshot.image_decode = snapshot.image_decode.saturating_add(deferred.elapsed);
    }
    log::info!(
        "app.startup: archives mounted count={} entries={entries} bytes={bytes} mount_ms={:.1}",
        storage.archive_count(),
        mount_time.as_secs_f64() * 1000.0,
    );
    log::info!(
        "app.startup: images decoded count={} decode_ms={:.1}",
        snapshot.images_decoded,
        snapshot.image_decode.as_secs_f64() * 1000.0,
    );
    log::info!(
        "app.startup: decoders opened audio={} video={}",
        snapshot.audio_decoders_opened,
        snapshot.video_decoders_opened,
    );
    log::info!(
        "app.startup: entry scripts count={} scripts_ms={:.1} startup_ms={:.1}",
        snapshot.startup_scripts,
        snapshot.startup_script_time.as_secs_f64() * 1000.0,
        startup_time.as_secs_f64() * 1000.0,
    );
}

/// Installs the seam that reads a pose surface back into the CPU image.
///
/// The pose the motion player draws lives on the backend, so a script that
/// reads the pixels of a layer that shows a pose asks the scene for them,
/// and the scene asks the engine, which owns the backend. The seam reaches
/// the engine, which lives in the boxed host from here on.
#[allow(unsafe_code)] // the seam reaches the engine, which outlives it
fn install_pose_sync(host: &mut Box<Host>) {
    // The engine's address, as a number: the seam is `Send`, so it carries
    // the address and not a pointer.
    let engine = host.engine_mut() as *mut engine::Engine as usize;
    host.engine_mut()
        .install_pose_sync(engine::scene::PoseSync::new(move |bitmap| {
            let engine = engine as *mut engine::Engine;
            // SAFETY: the engine lives in the boxed host, which outlives the
            // scene that holds this seam, and the read-back touches only the
            // engine's own pipeline and render state. The closure is called
            // only from the thread that owns the engine, which is the thread
            // that owns the scene that holds it: the engine is
            // single-threaded, so the call never crosses a thread boundary.
            unsafe { (*engine).sync_pose_pixels(bitmap) }.map_err(|error| error.to_string())
        }));
}

/// The path an archive is mounted under.
///
/// A relative path is resolved against the mount root, the same way the
/// mount resolves it; an absolute path is used as given.
fn resolved_archive_path(storage: &Storage, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        storage.game_dir().join(path)
    }
}

/// The number of entries in the archive mounted at `path` when it holds
/// the boot scripts (`startup.tjs` or `system/Initialize.tjs`), `None` when
/// it holds neither.
///
/// The archive entry lookup is case-insensitive, so either spelling finds the
/// same entry. A relative `path` is resolved against the mount root, the
/// same way the mount resolves it; a path that is not one of the mounted
/// archives holds no boot scripts.
fn boot_script_count(storage: &Storage, path: &Path) -> Option<usize> {
    let path = resolved_archive_path(storage, path);
    let mut entries = None;
    storage.for_each_archive(|mounted, archive| {
        if mounted == path.as_path()
            && (archive.entry("startup.tjs").is_some()
                || archive.entry("system/Initialize.tjs").is_some())
        {
            entries = Some(archive.len());
        }
    });
    entries
}

/// The project path for a directory-only launch.
///
/// The project decides whether a relative auto path resolves inside an archive
/// (`Storages.addAutoPath("system/")` searches the project archive's
/// `system/`) or on disk, so a launch that mounts archives needs one of them as
/// the project. A directory launch names no archive, so the path is
/// reconstructed: the conventional `data.xp3` when it mounted, else the
/// archive that holds the boot scripts, else the folder itself.
///
/// Several archives can hold the boot scripts: a game ships the archive it
/// is played from and a patch archive, and the patch carries a copy of
/// `startup.tjs`. The project is the archive the game is played from, so the
/// data archive is chosen over the patch: the patch holds the changed files
/// and the game registers it itself as an auto path
/// (`Storages.addAutoPath("patch.xp3>")`), so its files are reached through
/// the auto path and not through the project. The data archive is the bigger
/// of the two, so the boot-script archive with the most entries is the
/// project.
///
/// Only a mounted archive can be the project. The project archive is opened on
/// demand for a relative lookup, so an archive that failed to mount cannot
/// serve a file and must not be named; `is_mounted` reports which of the
/// discovered archives are mounted.
fn directory_project(
    base_dir: &Path,
    discovered: &[PathBuf],
    boot_script_count: impl Fn(&Path) -> Option<usize>,
    is_mounted: impl Fn(&Path) -> bool,
) -> PathBuf {
    if let Some(data) = discovered.iter().find(|path| {
        path.file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("data.xp3"))
            && is_mounted(path)
    }) {
        return data.clone();
    }
    if let Some(archive) = data_archive(discovered, boot_script_count) {
        return archive.to_path_buf();
    }
    base_dir.to_path_buf()
}

/// The project directory of a project selection: the folder the project
/// archive lives in, or the base directory when the project is the folder
/// itself.
///
/// The project directory is where the disk namespace and the app-path
/// scripts live, so it is the game folder even when the launch named its
/// parent as the base directory.
fn project_app_dir(base_dir: &Path, project: &Path) -> PathBuf {
    if project == base_dir {
        return base_dir.to_path_buf();
    }
    project
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| base_dir.to_path_buf())
}

/// The boot-script archive with the most entries, `None` when no candidate
/// holds the boot scripts.
///
/// The first candidate wins a tie, so the discovery order decides.
fn data_archive(
    candidates: &[PathBuf],
    boot_script_count: impl Fn(&Path) -> Option<usize>,
) -> Option<&Path> {
    let mut best: Option<(&Path, usize)> = None;
    for path in candidates {
        let Some(entries) = boot_script_count(path) else {
            continue;
        };
        if best.is_none_or(|(_, best_entries)| entries > best_entries) {
            best = Some((path.as_path(), entries));
        }
    }
    best.map(|(path, _)| path)
}

/// The project path for an explicit `--archive` list: the archive holding the
/// boot scripts, else the first named archive, else the directory.
///
/// Several named archives can hold the boot scripts; the data archive is the
/// project, the same way a directory launch chooses it.
///
/// The mount order and precedence are unchanged: every named archive is still
/// mounted in order and a later mount still overrides an earlier one outside
/// the project archive.
fn explicit_project(
    base_dir: &Path,
    archives: &[PathBuf],
    boot_script_count: impl Fn(&Path) -> Option<usize>,
) -> PathBuf {
    data_archive(archives, boot_script_count)
        .map(Path::to_path_buf)
        .or_else(|| archives.first().cloned())
        .unwrap_or_else(|| base_dir.to_path_buf())
}

/// The `.tpm` plugin files loaded at startup, in ASCII filename order.
///
/// The scan keeps regular files whose name ends in `.tpm` (case-insensitive)
/// in the exe directory, `<exe>/system` and `<exe>/plugin`, sorts the
/// combined list by file name and loads each. The scan is the composition
/// root's job: compat owns no file-system access. A folder that cannot be
/// listed contributes nothing: the scan logs it and carries on, so an
/// unreadable folder never stops the startup.
fn discover_tpm_plugins(fs: &FileSystem, base_dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for dir in [
        base_dir.to_path_buf(),
        base_dir.join("system"),
        base_dir.join("plugin"),
    ] {
        let entries = match list(fs, &FsPath::host(dir)) {
            Ok(entries) => entries,
            Err(error) => {
                // The folder contributes nothing and the scan carries on:
                // a folder that cannot be listed never stops the startup.
                log::warn!("app.startup: cannot list a plugin folder: {error}");
                continue;
            }
        };
        for entry in entries {
            if !entry.is_dir && has_tpm_extension(&entry.name) {
                found.push(entry.name);
            }
        }
    }
    // ASCII filename order.
    found.sort();
    found
}

/// Whether `name` ends in `.tpm`, case-insensitively.
///
/// The suffix is matched without regard to case.
fn has_tpm_extension(name: &str) -> bool {
    name.len() >= 4 && name.as_bytes()[name.len() - 4..].eq_ignore_ascii_case(b".tpm")
}

/// Runs one startup script through `exec_storage` and records its cost.
fn run_startup_script(
    vm: &VmHost,
    storage: &Storage,
    name: &str,
    stats: &StartupStats,
) -> Result<(), String> {
    let started = Instant::now();
    let result = compat::exec_storage(vm.engine(), storage, name);
    stats.record_startup_script(started.elapsed());
    result
}

/// Runs the resolved startup sequence.
///
/// `patch.tjs` and `AfterStartup.tjs` are app-path only and non-fatal (their
/// errors are reported but do not stop startup); `startup.tjs` is searched and,
/// when it is absent, `system/Initialize.tjs` is the boot script. A startup
/// script that is present and fails is reported, never retried.
fn run_startup(
    vm: &VmHost,
    storage: &Storage,
    plan: &StartupPlan,
    stats: &StartupStats,
) -> Result<(), GameError> {
    if let Some(name) = &plan.patch
        && let Err(error) = run_startup_script(vm, storage, name, stats)
    {
        log::warn!("app.startup: script={name} error={error}");
    }

    match &plan.startup {
        Some(startup) => {
            if let Err(error) = run_startup_script(vm, storage, startup, stats) {
                return Err(GameError::Startup {
                    script: startup.clone(),
                    error,
                });
            }
        }
        None => match &plan.fallback {
            Some(fallback) => {
                run_startup_script(vm, storage, fallback, stats).map_err(|error| {
                    GameError::Startup {
                        script: fallback.clone(),
                        error,
                    }
                })?;
            }
            None => return Err(GameError::NoStartup),
        },
    }

    if let Some(name) = &plan.after
        && let Err(error) = run_startup_script(vm, storage, name, stats)
    {
        log::warn!("app.startup: script={name} error={error}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::InjectedFrameTime;

    /// Serializes the tests that bind the process-global VM.
    fn vm_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// A unique temporary directory, removed by the caller.
    fn unique_temp_dir(tag: &str) -> PathBuf {
        let mut base = std::env::temp_dir();
        base.push(format!(
            "krkr-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        base
    }

    /// Builds a valid attribution for `frame` whose body spent `body_ms` in
    /// the `frame_tail` phase.
    fn attribution_for(frame: u64, body_ms: f64, host_render_ms: f64) -> FrameAttribution {
        let mut attribution = FrameAttribution::default();
        attribution.record(
            FramePhases {
                frame_tail_ms: body_ms,
                body_ms,
                ..FramePhases::default()
            },
            TickPhases {
                input_begin_ms: 1.0,
                input_events_ms: 2.0,
                input_end_ms: 0.5,
                tick_ms: body_ms + 3.5 + 4.0,
                front_end: None,
            },
            StepReport {
                frame_index: frame,
                sync_ms: 0.5,
                upload_ms: 0.4,
                prune_ms: 0.1,
                project_ms: 0.2,
                render_ms: host_render_ms,
                upload_timings: Some(render::UploadTimings {
                    create_ms: 1.5,
                    stage_ms: 2.5,
                    submit_ms: 0.5,
                    wait_ms: 0.3,
                }),
                ..StepReport::default()
            },
            Some(render::FrameTimings {
                acquire_ms: 1.5,
                present_ms: 2.5,
                submit_ms: 0.7,
                recreate_ms: 0.0,
                fence_wait_ms: 0.5,
            }),
            PoolWork {
                jobs: 2,
                elapsed_ms: 12.0,
            },
            FrameCosts {
                audio_ms: 3.0,
                host_ms: host_render_ms + 1.0,
                total_ms: body_ms + 3.5 + 4.0 + host_render_ms + 1.0 + 3.0,
            },
        );
        attribution
    }

    /// The pool's counters are cumulative for the pool's whole life, so a
    /// frame's work is the difference between the counters at the end of the
    /// frame and the counters at its start. A frame in which the pool ran
    /// nothing reports zero, and a host with no pool reports nothing.
    #[test]
    fn the_pool_work_is_the_delta_over_the_frame() {
        let before = JobStats {
            jobs: 7,
            elapsed: Duration::from_millis(120),
        };
        let after = JobStats {
            jobs: 9,
            elapsed: Duration::from_millis(170),
        };
        let work = PoolWork::between(Some(before), Some(after));
        assert_eq!(work.jobs, 2, "the frame's own jobs");
        assert!(
            (work.elapsed_ms - 50.0).abs() < 1e-9,
            "the frame's own pool time was {}",
            work.elapsed_ms
        );

        let idle = PoolWork::between(Some(after), Some(after));
        assert_eq!(idle.jobs, 0, "a frame with no decode work");
        assert_eq!(idle.elapsed_ms, 0.0, "a frame with no decode work");

        let detached = PoolWork::between(None, None);
        assert_eq!(detached.jobs, 0, "a host with no pool attached");
        assert_eq!(detached.elapsed_ms, 0.0, "a host with no pool attached");
    }

    /// A fast frame emits nothing, even from a frame that was itself slow.
    #[test]
    fn fast_gap_emits_nothing() {
        let attribution = attribution_for(7, 480.0, 10.0);
        assert!(!attribution.is_slow(16.0, DEFAULT_SLOW_FRAME_MS));
    }

    /// The first frame has no predecessor, so a large gap for it emits
    /// nothing rather than attributing a frame that never ran.
    #[test]
    fn first_frame_emits_nothing() {
        let attribution = FrameAttribution::default();
        assert!(!attribution.is_slow(900.0, DEFAULT_SLOW_FRAME_MS));
    }

    /// The report names the **previous** frame and accounts the gap as
    /// `previous total + platform wait + unaccounted`.
    #[test]
    fn the_report_names_the_previous_frame_and_balances_the_gap() {
        let attribution = attribution_for(7, 480.0, 10.0);
        let timings = attribution.timings.expect("timings recorded");
        let report = attribution.slow_frame_report(
            520.0,
            FramePacing {
                poll_ms: 15.0,
                input_ms: 4.0,
            },
        );

        // The log site prefixes the report with the subsystem, so the record
        // is the prefixed report.
        let record = format!("app.frame: {report}");
        let header = record.lines().next().expect("the record has a header");
        assert!(
            header.starts_with("app.frame: slow frame=7 "),
            "the header names the subsystem and the frame: {header}"
        );
        assert!(
            header.contains("presented=false"),
            "a slow gap names whether the frame it spans reached the surface: {header}"
        );
        assert!(header.contains("gap_ms=520.0"), "header was: {header}");
        assert!(
            header.contains("dominant=phases.frame_tail dominant_ms=480.0"),
            "the header names the dominant cost: {header}"
        );
        for cost in [
            "cost phases.frame_tail=480.0",
            "cost vm.input_begin=1.0",
            "cost vm.input_events=2.0",
            "cost vm.input_end=0.5",
            "cost vm.tick_residual=4.0",
            "cost pool.elapsed=12.0",
            "cost host.audio=3.0",
            "cost host.sync_upload=0.4",
            "cost host.sync_prune=0.1",
            "cost host.project=0.2",
            "cost host.render=10.0",
            "cost host.host_residual=0.3",
            "cost gpu.acquire=1.5",
            "cost gpu.present=2.5",
            "cost gpu.submit=0.7",
            "cost gpu.fence_wait=0.5",
            "cost wait.input=4.0",
            "cost wait.unaccounted=3.5",
        ] {
            assert!(report.contains(cost), "the report has no {cost}: {report}");
        }
        // total was 480 + 7.5 + 10 + 1 + 3 = 501.5, so 520 - 501.5 - 15 = 3.5.
        assert!(
            report.contains(concat!(
                "residual tick_residual_ms=4.0 host_residual_ms=0.3 ",
                "unaccounted_ms=3.5 pool_jobs=2"
            ),),
            "the report names the residuals and the pool's jobs: {report}"
        );
        // The upload's steps are the breakdown of the host's upload cost.
        assert!(
            report.contains("upload create_ms=1.5 stage_ms=2.5 submit_ms=0.5 wait_ms=0.3"),
            "the report breaks the upload down: {report}"
        );
        assert!(
            report.contains(concat!(
                "total body_ms=480.0 tick_ms=487.5 host_sync_ms=0.5 ",
                "host_total_ms=11.0 total_ms=501.5 platform_wait_ms=15.0"
            ),),
            "the report names the totals: {report}"
        );
        assert_eq!(timings.present_ms, 2.5);
    }
    /// After the next frame is recorded, the following slow gap names that
    /// new frame, not the old one: the attribution tracks the last frame.
    #[test]
    fn the_report_follows_the_most_recent_frame() {
        let mut attribution = attribution_for(7, 480.0, 10.0);
        let first = attribution.slow_frame_report(520.0, FramePacing::default());
        assert!(first.contains("frame=7 "), "report was: {first}");

        attribution.record(
            FramePhases {
                frame_tail_ms: 250.0,
                body_ms: 250.0,
                ..FramePhases::default()
            },
            TickPhases {
                tick_ms: 250.0,
                ..TickPhases::default()
            },
            StepReport {
                frame_index: 8,
                ..StepReport::default()
            },
            None,
            PoolWork::default(),
            FrameCosts {
                audio_ms: 0.0,
                host_ms: 0.0,
                total_ms: 300.0,
            },
        );
        let second = attribution.slow_frame_report(320.0, FramePacing::default());
        assert!(second.contains("frame=8 "), "report was: {second}");
        assert!(
            second.contains("cost phases.frame_tail=250.0"),
            "report was: {second}"
        );
        assert!(!second.contains("frame=7"), "report was: {second}");
    }
    /// The ranked cost entries of a report: the label and the milliseconds.
    fn ranked_costs(report: &str) -> Vec<(String, f64)> {
        let mut costs = Vec::new();
        for line in report.lines() {
            // The front end's breakdown follows the ranked costs and is a
            // breakdown of one of them, not costs of their own.
            if line.starts_with("front end") {
                break;
            }
            let Some(rest) = line.trim().strip_prefix("cost ") else {
                continue;
            };
            let Some((label, value)) = rest.split_once('=') else {
                continue;
            };
            let Some(ms) = value.parse::<f64>().ok() else {
                continue;
            };
            costs.push((label.to_owned(), ms));
        }
        costs
    }
    /// The report breaks the frame down: every measured cost is listed,
    /// largest first, and the header names the dominant one.
    #[test]
    fn the_report_ranks_the_costs_and_names_the_cause() {
        let attribution = attribution_for(7, 480.0, 10.0);
        let report = attribution.slow_frame_report(
            520.0,
            FramePacing {
                poll_ms: 15.0,
                input_ms: 4.0,
            },
        );

        let first = report.lines().next().expect("the report has a first line");
        assert!(first.contains("frame=7"), "first line was: {first}");
        assert!(first.contains("gap_ms=520.0"), "first line was: {first}");
        assert!(
            first.contains("dominant=phases.frame_tail dominant_ms=480.0"),
            "first line was: {first}"
        );

        let costs = ranked_costs(&report);
        assert_eq!(costs.len(), 28, "every measured cost is listed: {report}");
        assert_eq!(costs[0].0, "phases.frame_tail");
        assert_eq!(costs[1].0, "pool.elapsed");
        assert_eq!(costs[2].0, "host.render");
        for pair in costs.windows(2) {
            assert!(
                pair[0].1 >= pair[1].1,
                "the costs are ranked largest first: {report}"
            );
        }
        // Every section the frame's measurements come from is named.
        for section in ["phases.", "vm.", "pool.", "host.", "gpu.", "wait."] {
            assert!(
                report.contains(section),
                "the report names no {section} cost: {report}"
            );
        }

        assert!(
            report.contains(concat!(
                "residual tick_residual_ms=4.0 host_residual_ms=0.3 ",
                "unaccounted_ms=3.5 pool_jobs=2"
            ),),
            "the report names the residuals and the pool's jobs: {report}"
        );
        assert!(
            report.contains(concat!(
                "total body_ms=480.0 tick_ms=487.5 host_sync_ms=0.5 ",
                "host_total_ms=11.0 total_ms=501.5 platform_wait_ms=15.0"
            ),),
            "the report names the totals: {report}"
        );
    }
    /// The script compilation is one cost of the VM section, and its phases
    /// are the breakdown of it: the tick's residual holds what the
    /// compilation does not cover.
    #[test]
    fn the_front_end_is_one_cost_of_the_vm_section() {
        let mut attribution = attribution_for(7, 480.0, 10.0);
        attribution.tick.front_end = Some(FrontEndPhases {
            total_ms: 2.0,
            lexer_ms: 0.5,
            parser_ms: 1.0,
            generator_ms: 0.3,
            image_ms: 0.2,
        });
        // The tick was 487.5 ms: the input segments took 3.5 ms, the polls
        // 480 ms and the compilation 2 ms, so the residual is 2.0 ms.
        assert_eq!(attribution.tick_residual(), 2.0);

        let report = attribution.slow_frame_report(520.0, FramePacing::default());
        assert!(
            report.contains("cost vm.front_end=2.0"),
            "the compilation is a cost of the vm section: {report}"
        );
        assert!(
            report.contains("cost vm.tick_residual=2.0"),
            "the residual holds what the compilation does not cover: {report}"
        );
        // The phases are the breakdown of that one cost, not costs of their
        // own, so they are not in the ranked list.
        let costs = ranked_costs(&report);
        assert_eq!(costs.len(), 29, "every measured cost is listed: {report}");
        assert!(
            !costs.iter().any(|(name, _)| name.starts_with("front_end")),
            "the phases are no costs of their own: {report}"
        );
        assert!(
            report.contains(concat!(
                "front_end lexer_ms=0.5 parser_ms=1.0 generator_ms=0.3 ",
                "image_ms=0.2 residual_ms=0.0 total_ms=2.0"
            ),),
            "the report breaks the compilation down: {report}"
        );
    }
    /// The VM's analysis names the dominant phase first, then the rest, and
    /// closes with the residual.
    #[test]
    fn the_vm_analysis_names_the_dominant_phase_first() {
        let stats = CompileStats {
            compiles: 3,
            code_units: 120,
            bytes: 240,
            total_ms: 10.0,
            lexer_ms: 2.0,
            parser_ms: 5.0,
            generator_ms: 2.5,
            image_ms: 0.5,
        };
        let report = vm_report(&stats);
        assert!(report.contains("compiles=3"), "report was: {report}");
        assert!(report.contains("code_units=120"), "report was: {report}");
        assert!(report.contains("bytes=240"), "report was: {report}");
        assert!(
            report.contains("dominant=parser dominant_ms=5.0"),
            "report was: {report}"
        );
        assert!(report.contains("cost parser=5.0"), "report was: {report}");
        assert!(
            report.contains("cost generator=2.5"),
            "report was: {report}"
        );
        assert!(report.contains("cost lexer=2.0"), "report was: {report}");
        assert!(report.contains("cost image=0.5"), "report was: {report}");
        assert!(
            report.contains("residual residual_ms=0.0"),
            "report was: {report}"
        );
    }
    /// A run that has spent its reporting budget stops reporting and says so
    /// once.
    #[test]
    fn the_reporting_budget_stops_the_reports_and_says_so_once() {
        let mut reporting = SlowReporting {
            budget: Some(Duration::from_millis(10)),
            ..SlowReporting::default()
        };
        assert!(reporting.allows_report(), "the budget is not spent yet");

        reporting.charge(Duration::from_millis(4));
        assert!(reporting.allows_report(), "the budget is not spent yet");
        assert_eq!(reporting.reports, 1, "the charged report is counted");

        reporting.charge(Duration::from_millis(7));
        assert!(!reporting.allows_report(), "the budget is spent");

        let note = reporting
            .exhaustion_note()
            .expect("the note names the budget");
        assert!(note.contains("budget_ms=10"), "note was: {note}");
        assert!(note.contains("reports=2"), "note was: {note}");
        assert!(
            reporting.exhaustion_note().is_none(),
            "the note is said once"
        );
    }

    /// A budget of zero reports no slow frame at all.
    #[test]
    fn a_zero_budget_reports_no_slow_frame() {
        let mut reporting = SlowReporting {
            budget: Some(Duration::ZERO),
            ..SlowReporting::default()
        };
        assert!(!reporting.allows_report(), "no report fits in no budget");
        let note = reporting
            .exhaustion_note()
            .expect("the note names the budget");
        assert!(note.contains("budget_ms=0"), "note was: {note}");
        assert!(note.contains("reports=0"), "note was: {note}");
    }

    /// An unbounded budget always allows a report.
    #[test]
    fn an_unbounded_budget_always_allows_a_report() {
        let mut reporting = SlowReporting::default();
        assert!(reporting.allows_report());
        reporting.charge(Duration::from_secs(30));
        assert!(reporting.allows_report());
        assert!(reporting.exhaustion_note().is_none());
    }

    /// The reference auto-load scan: regular `*.tpm` files only, from the exe
    /// directory, `<exe>/system` and `<exe>/plugin`, sorted by file name
    /// (`reference/cpp/core/plugin/PluginImpl.cpp:76-88`, `:163-168`).
    #[test]
    fn tpm_scan_keeps_regular_tpm_files_from_three_dirs_in_name_order() {
        let base = unique_temp_dir("tpm-scan");
        std::fs::create_dir_all(base.join("system")).expect("system dir");
        std::fs::create_dir_all(base.join("plugin")).expect("plugin dir");
        // A directory whose name ends in `.tpm` is not a plugin file.
        std::fs::create_dir_all(base.join("subdir.tpm")).expect("a .tpm directory");
        for (dir, name) in [
            (&base, "b.tpm"),
            (&base, "a.tpm"),
            (&base, "notes.txt"),
            (&base, "c.TPM"),
            (&base.join("system"), "d.tpm"),
            (&base.join("plugin"), "a.tpm"),
        ] {
            std::fs::write(dir.join(name), b"x").expect("write fixture");
        }

        let fs = FileSystem::host(base.clone());
        let found = discover_tpm_plugins(&fs, &base);
        assert_eq!(
            found,
            vec![
                "a.tpm".to_string(),
                "a.tpm".to_string(),
                "b.tpm".to_string(),
                "c.TPM".to_string(),
                "d.tpm".to_string(),
            ],
            "only regular .tpm files from all three dirs, in ASCII name order"
        );

        // A missing directory contributes nothing (the reference tolerates it).
        let missing = base.join("does-not-exist");
        let empty = discover_tpm_plugins(&FileSystem::host(missing.clone()), &missing);
        assert!(
            empty.is_empty(),
            "missing dirs contribute nothing: {empty:?}"
        );

        std::fs::remove_dir_all(&base).expect("cleanup");
    }

    /// Production attaches the storage before the compat surface is installed
    /// (`VmHost::with_default_services`), so the `xp3filter` plugin installs
    /// its L2 seam during registration — before the deferred hook in
    /// `activate_deferred_plugins` ever runs. Without the ordering fix the
    /// seam is still `None` here.
    #[test]
    #[allow(unsafe_code)] // the service attach takes the storage pointer
    fn vm_attaches_services_before_install_so_xp3_filter_registers() {
        let _lock = vm_lock();
        let base = unique_temp_dir("xp3-registration");
        std::fs::create_dir_all(&base).expect("game dir");
        std::fs::write(base.join("xp3filter.tjs"), "// no-op filter\n").expect("filter script");
        let mut storage = Box::new(
            Storage::mount_archives(
                FileSystem::host(base.clone()),
                base.clone(),
                std::iter::empty::<&str>(),
            )
            .expect("mount storage"),
        );
        let vm = VmHost::with_default_services(|services| unsafe {
            services.attach_storage(storage.as_mut() as *mut Storage);
        })
        .expect("create vm host");
        assert!(
            storage.xp3_extraction_filter.is_some(),
            "the storage attached before install must be visible at plugin \
             registration, which installs the xp3 filter seam"
        );
        drop(vm);
        drop(storage);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The production entry point leaves the seam installed after
    /// `GameHost::open`, proving the composition root reaches the plugin's
    /// registration with the storage attached.
    #[test]
    fn game_host_open_installs_the_xp3_filter_seam() {
        let _lock = vm_lock();
        let base = unique_temp_dir("xp3-gamehost");
        std::fs::create_dir_all(&base).expect("game dir");
        std::fs::write(base.join("xp3filter.tjs"), "// no-op filter\n").expect("filter script");
        std::fs::write(base.join("startup.tjs"), "// no-op startup\n").expect("startup script");
        let host = crate::Host::new(crate::HostConfig::headless()).expect("headless host");
        let game = GameHost::open(host, Vec::new(), base.clone()).expect("open game");
        assert!(
            game.storage().xp3_extraction_filter.is_some(),
            "GameHost::open must leave the xp3 filter seam installed"
        );
        drop(game);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// One `step` is one engine frame: the timer registry advances with the
    /// frame clock, the game's hook (the VM frame body) delivers what fired,
    /// and the scene is drawn afterwards. The script counter therefore advances
    /// only because `Engine::step` ran the app's hook.
    ///
    /// The reference fires a timer whose deadline the frame tick passed
    /// (`reference/cpp/core/utils/impl/TimerImpl.cpp:110-143`) and runs the
    /// per-frame update hook before `drawScene`
    /// (`reference/cpp/core/environ/RenderUtils.h:13-24`).
    #[test]
    fn step_runs_the_game_hook_inside_the_engine_frame() {
        let _lock = vm_lock();
        let base = unique_temp_dir("frame-hook");
        std::fs::create_dir_all(&base).expect("game dir");
        std::fs::write(
            base.join("startup.tjs"),
            "var fired = 0;\n\
             var ticker = new Timer(function() { fired++; }, '');\n\
             ticker.interval = 1;\n\
             ticker.enabled = 1;\n",
        )
        .expect("startup script");
        let host = crate::Host::new(crate::HostConfig::headless()).expect("headless host");
        let mut game = GameHost::open(host, Vec::new(), base.clone()).expect("open game");

        fn fired(game: &GameHost) -> i64 {
            match game.vm().eval("fired", "t").expect("eval `fired`") {
                tjs::TjsValue::Integer(value) => value,
                other => panic!("expected Integer for `fired`, got {other:?}"),
            }
        }

        assert_eq!(fired(&game), 0, "no frame has run yet");
        let clock = InjectedFrameTime::new(16.0);
        for _ in 0..3 {
            game.step(&clock, &[]).expect("step");
        }
        assert!(
            fired(&game) >= 1,
            "the engine frame must run the hook that delivers the fired timer"
        );
        assert_eq!(game.host().frame_index(), 3);

        drop(game);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The composition root maps pointer and touch positions from device
    /// pixels into VM pixels before the VM sees them, so hit-testing stays in
    /// the scene's own space. Every other event carries no position and passes
    /// through.
    ///
    /// The reference receives input in the window's own pixels
    /// (`reference/cpp/core/visual/LayerManager.cpp:345-356` hit-tests in
    /// primary-layer coordinates). Separating the framebuffer from the VM size
    /// and mapping back into it is the D40 presentation extension, not
    /// reference behaviour.
    #[test]
    fn pointer_and_touch_events_are_mapped_into_vm_pixels() {
        // A 320x240 VM surface in a 640x480 framebuffer: scale 2, no letterbox.
        let translation = PixelTranslation::fit((320, 240), (640, 480)).expect("fittable sizes");

        let moved = PlatformEvent::Input(InputEvent::PointerMoved { x: 200.0, y: 100.0 });
        assert_eq!(
            translate_event(Some(translation), &moved),
            PlatformEvent::Input(InputEvent::PointerMoved { x: 100.0, y: 50.0 })
        );

        let touch = PlatformEvent::Input(InputEvent::Touch {
            id: 7,
            phase: api::host::TouchPhase::Moved,
            x: 200.0,
            y: 100.0,
        });
        assert_eq!(
            translate_event(Some(translation), &touch),
            PlatformEvent::Input(InputEvent::Touch {
                id: 7,
                phase: api::host::TouchPhase::Moved,
                x: 100.0,
                y: 50.0,
            })
        );

        let key = PlatformEvent::Input(InputEvent::Key {
            code: api::input::PhysicalKey::Enter,
            pressed: true,
        });
        assert_eq!(translate_event(Some(translation), &key), key);
        assert_eq!(translate_event(None, &key), key);
    }

    /// A directory launch names no archive, so the project path is
    /// reconstructed. The conventional boot archive `data.xp3` wins even
    /// though discovery sorts `bgimage.xp3` before it.
    // The reference only asks whether the project path is a storage and
    // appends the archive delimiter when it is
    // (`reference/cpp/core/base/impl/SysInitImpl.cpp:160-165`).
    #[test]
    fn directory_project_prefers_data_xp3() {
        let base = Path::new("/game");
        let discovered = [
            PathBuf::from("/game/bgimage.xp3"),
            PathBuf::from("/game/data.xp3"),
        ];
        assert_eq!(
            directory_project(base, &discovered, |_| None, |_| true),
            PathBuf::from("/game/data.xp3")
        );
    }

    /// The project directory is the folder the project archive lives in, so a
    /// launch whose base directory is the *parent* of the game folder still
    /// roots the disk namespace and the app-path scripts in the game folder.
    ///
    /// The reference's project directory is the launch path, and the app path
    /// the scripts see is that directory
    /// (`reference/cpp/core/base/impl/StorageImpl.cpp:503-509`,
    /// `reference/cpp/core/environ/Application.cpp:319`,
    /// `reference/cpp/core/base/impl/SysInitImpl.cpp:160-165`).
    #[test]
    fn the_project_directory_is_the_project_archives_folder() {
        let base = Path::new("/games");
        let project = directory_project(
            base,
            &[PathBuf::from("/games/LimeLight/data.xp3")],
            |_| None,
            |_| true,
        );
        assert_eq!(
            project_app_dir(base, &project),
            PathBuf::from("/games/LimeLight")
        );
    }

    /// A folder project (no archive at all) keeps the base directory as the
    /// project directory.
    #[test]
    fn a_folder_project_keeps_the_base_directory() {
        let base = Path::new("/games/LimeLight");
        let project = directory_project(base, &[], |_| None, |_| true);
        assert_eq!(project, base);
        assert_eq!(project_app_dir(base, &project), base);
    }

    /// The conventional name is matched without regard to case.
    #[test]
    fn directory_project_matches_the_data_name_case_insensitively() {
        let base = Path::new("/game");
        let discovered = [PathBuf::from("/game/DATA.XP3")];
        assert_eq!(
            directory_project(base, &discovered, |_| None, |_| true),
            PathBuf::from("/game/DATA.XP3")
        );
    }

    /// A `data.xp3` that did not mount is not the project: the archive that
    /// holds the boot scripts and did mount takes its place.
    // The reference appends the archive delimiter to the project path only
    // when that path is a storage
    // (`reference/cpp/core/base/impl/SysInitImpl.cpp:160-165`), so a path
    // that names no readable archive cannot be one.
    #[test]
    fn directory_project_skips_a_data_archive_that_did_not_mount() {
        let base = Path::new("/game");
        let discovered = [
            PathBuf::from("/game/data.xp3"),
            PathBuf::from("/game/bbb.xp3"),
        ];
        assert_eq!(
            directory_project(
                base,
                &discovered,
                |path| path.ends_with("bbb.xp3").then_some(1),
                |path| !path.ends_with("data.xp3"),
            ),
            PathBuf::from("/game/bbb.xp3")
        );
    }

    /// Without `data.xp3`, the archive that holds the boot scripts is the
    /// project.
    #[test]
    fn directory_project_falls_back_to_the_boot_script_archive() {
        let base = Path::new("/game");
        let discovered = [
            PathBuf::from("/game/aaa.xp3"),
            PathBuf::from("/game/bbb.xp3"),
        ];
        assert_eq!(
            directory_project(
                base,
                &discovered,
                |path| path.ends_with("bbb.xp3").then_some(1),
                |_| true,
            ),
            PathBuf::from("/game/bbb.xp3")
        );
    }

    /// A game ships the archive it is played from and a patch archive, and
    /// both carry a copy of `startup.tjs`. The project is the archive the game
    /// is played from, so the data archive wins over the patch: the patch
    /// holds the changed files and the game registers it itself as an auto
    /// path, so its files are reached through the auto path and not through
    /// the project.
    ///
    /// The reference takes the project from the launcher, which asks the user
    /// to pick an archive (`reference/cpp/core/environ/win32/Platform.cpp:89-104`);
    /// a directory launch has no user, so the port picks the data archive.
    #[test]
    fn directory_project_prefers_the_data_archive_over_a_patch_archive() {
        let base = Path::new("/game");
        let discovered = [
            PathBuf::from("/game/patch.xp3"),
            PathBuf::from("/game/game.xp3"),
        ];
        assert_eq!(
            directory_project(
                base,
                &discovered,
                |path| {
                    if path.ends_with("patch.xp3") {
                        Some(275)
                    } else {
                        Some(2671)
                    }
                },
                |_| true,
            ),
            PathBuf::from("/game/game.xp3")
        );
    }

    /// With no boot archive, the directory is the folder project.
    #[test]
    fn directory_project_falls_back_to_the_folder() {
        let base = Path::new("/game");
        assert_eq!(
            directory_project(base, &[], |_| None, |_| true),
            base.to_path_buf()
        );
    }

    /// A `data.xp3` that did not mount and holds no boot archive leaves the
    /// folder as the project.
    #[test]
    fn directory_project_falls_back_to_the_folder_when_data_did_not_mount() {
        let base = Path::new("/game");
        let discovered = [PathBuf::from("/game/data.xp3")];
        assert_eq!(
            directory_project(base, &discovered, |_| None, |_| false),
            base.to_path_buf()
        );
    }

    /// A directory launch whose conventional `data.xp3` cannot be mounted
    /// keeps the folder as the project, so the loose files next to it stay
    /// reachable.
    ///
    /// The project archive is opened on demand for a relative lookup, so an
    /// archive that failed to mount fails the lookup instead of serving the
    /// file. The reference asks the same question of the project path — is it
    /// a storage? — and appends the archive delimiter when it is
    /// (`reference/cpp/core/base/impl/SysInitImpl.cpp:160-165`).
    #[test]
    fn directory_launch_skips_an_unmountable_data_archive() {
        let _lock = vm_lock();
        let base = unique_temp_dir("unmountable-data");
        std::fs::create_dir_all(&base).expect("game dir");
        std::fs::write(base.join("data.xp3"), b"not an xp3 archive").expect("corrupt archive");
        std::fs::write(base.join("startup.tjs"), "// no-op startup\n").expect("startup script");
        let host = crate::Host::new(crate::HostConfig::headless()).expect("headless host");
        let game = GameHost::open(host, Vec::new(), base.clone())
            .expect("the folder project reaches the loose startup script");
        assert_eq!(
            game.storage().archive_count(),
            0,
            "the archive that failed to mount is not mounted"
        );
        drop(game);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The boot-script predicate reads the mounted archives: an archive with
    /// `startup.tjs` holds the boot script, an archive with only
    /// `system/Initialize.tjs` holds the fallback, and an archive with neither
    /// holds neither. A relative archive path resolves against the app
    /// directory, the way the mount resolves it. The entry count of a
    /// boot-script archive is reported, so the data archive can be told from
    /// a patch archive.
    ///
    /// The reference checks an archive for the boot script by the normalized
    /// entry name (`reference/cpp/core/base/impl/StorageImpl.cpp:562-590`),
    /// and runs `system/Initialize.tjs` when `startup.tjs` is absent
    /// (`reference/cpp/core/base/ScriptMgnIntf.cpp:958-965`).
    #[test]
    fn boot_script_count_reads_the_mounted_archives() {
        let base = unique_temp_dir("boot-scripts");
        std::fs::create_dir_all(&base).expect("game dir");
        assert!(base.is_absolute(), "the app directory is absolute");
        let startup = base.join("startup.xp3");
        let initialize = base.join("initialize.xp3");
        let plain = base.join("plain.xp3");
        std::fs::write(
            &startup,
            testkit::build_xp3(&[("startup.tjs", b"// startup\n", false)]),
        )
        .expect("write the startup archive");
        std::fs::write(
            &initialize,
            testkit::build_xp3(&[("system/Initialize.tjs", b"// initialize\n", false)]),
        )
        .expect("write the initialize archive");
        std::fs::write(
            &plain,
            testkit::build_xp3(&[("readme.txt", b"nothing to boot\n", false)]),
        )
        .expect("write the plain archive");

        let storage = Storage::mount_archives(
            FileSystem::host(base.clone()),
            base.clone(),
            [&startup, &initialize, &plain],
        )
        .expect("mount the archives");

        assert_eq!(
            boot_script_count(&storage, &startup),
            Some(1),
            "an archive with startup.tjs holds the boot script"
        );
        assert_eq!(
            boot_script_count(&storage, &initialize),
            Some(1),
            "an archive with only system/Initialize.tjs holds the fallback"
        );
        assert_eq!(
            boot_script_count(&storage, &plain),
            None,
            "an archive with neither holds no boot script"
        );
        assert_eq!(
            boot_script_count(&storage, Path::new("startup.xp3")),
            Some(1),
            "a relative archive path resolves against the app directory"
        );
        assert_eq!(
            boot_script_count(&storage, Path::new("plain.xp3")),
            None,
            "a relative archive path resolves against the app directory"
        );
        assert_eq!(
            boot_script_count(&storage, Path::new("missing.xp3")),
            None,
            "an archive that is not mounted holds no boot script"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A present `startup.tjs` that fails is reported with its own error,
    /// never retried through the `system/Initialize.tjs` boot script.
    ///
    /// The reference runs `system/Initialize.tjs` when `startup.tjs` is
    /// absent (`reference/cpp/core/base/ScriptMgnIntf.cpp:958-965`); a
    /// startup script that exists and fails is the error.
    #[test]
    fn a_failing_startup_is_reported_not_retried() {
        let _lock = vm_lock();
        let base = unique_temp_dir("startup-failure");
        std::fs::create_dir_all(base.join("system")).expect("game dir");
        std::fs::write(base.join("startup.tjs"), b"@@@ not a TJS statement @@@\n")
            .expect("write the startup script");
        std::fs::write(base.join("system/Initialize.tjs"), "// the boot script\n")
            .expect("write the boot script");
        let host = crate::Host::new(crate::HostConfig::headless()).expect("headless host");
        let error = GameHost::open(host, Vec::new(), base.clone())
            .err()
            .expect("a failing startup script is an error");
        match error {
            GameError::Startup { script, .. } => {
                assert_eq!(script, "startup.tjs", "the failing script is reported");
            }
            other => panic!("expected a startup error, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A directory launch with only `boot.xp3` uses it as the project: the
    /// relative name resolves inside the project archive, ahead of the loose
    /// file with the same name.
    ///
    /// The reference makes the project path the current directory and appends
    /// the archive delimiter when that path is a storage
    /// (`reference/cpp/core/base/impl/SysInitImpl.cpp:160-165`), so the
    /// current directory is the archive and its files shadow the app path.
    #[test]
    fn directory_launch_uses_the_boot_archive_as_the_project() {
        let _lock = vm_lock();
        let base = unique_temp_dir("boot-archive-project");
        std::fs::create_dir_all(&base).expect("game dir");
        std::fs::write(
            base.join("boot.xp3"),
            testkit::build_xp3(&[
                ("startup.tjs", b"var booted = 1;\n", false),
                ("marker.txt", b"archive\n", false),
            ]),
        )
        .expect("write the boot archive");
        // The same name on disk: the project archive is searched first.
        std::fs::write(base.join("marker.txt"), b"disk\n").expect("loose marker");

        let host = crate::Host::new(crate::HostConfig::headless()).expect("headless host");
        let game = GameHost::open(host, Vec::new(), base.clone()).expect("open game");
        let location = game.storage().find("marker.txt").expect("find the marker");
        assert!(
            matches!(location, Some(engine::storage::Location::Archive(_, _))),
            "the project archive serves the relative name, got {location:?}"
        );
        match game.vm().eval("booted", "t").expect("eval `booted`") {
            tjs::TjsValue::Integer(1) => {}
            other => panic!("expected Integer 1 for `booted`, got {other:?}"),
        }
        drop(game);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A single explicit archive is the project.
    #[test]
    fn explicit_project_uses_the_named_archive() {
        let base = Path::new("/game");
        let archives = [PathBuf::from("/game/extra.xp3")];
        assert_eq!(
            explicit_project(base, &archives, |_| None),
            PathBuf::from("/game/extra.xp3")
        );
    }

    /// An explicit list prefers the archive that holds the boot scripts, not
    /// the first one named.
    #[test]
    fn explicit_project_prefers_the_boot_script_archive() {
        let base = Path::new("/game");
        let archives = [
            PathBuf::from("/game/data.xp3"),
            PathBuf::from("/game/patch.xp3"),
        ];
        assert_eq!(
            explicit_project(base, &archives, |path| {
                path.ends_with("patch.xp3").then_some(1)
            }),
            PathBuf::from("/game/patch.xp3")
        );
    }

    /// An explicit list with a patch archive and a data archive, both
    /// holding the boot scripts, takes the data archive: the same choice a
    /// directory launch makes.
    #[test]
    fn explicit_project_prefers_the_data_archive_over_a_patch_archive() {
        let base = Path::new("/game");
        let archives = [
            PathBuf::from("/game/patch.xp3"),
            PathBuf::from("/game/game.xp3"),
        ];
        assert_eq!(
            explicit_project(base, &archives, |path| {
                if path.ends_with("patch.xp3") {
                    Some(275)
                } else {
                    Some(2671)
                }
            }),
            PathBuf::from("/game/game.xp3")
        );
    }

    /// When no named archive holds the boot scripts, the first named archive
    /// is the project.
    #[test]
    fn explicit_project_falls_back_to_the_first_archive() {
        let base = Path::new("/game");
        let archives = [
            PathBuf::from("/game/data.xp3"),
            PathBuf::from("/game/patch.xp3"),
        ];
        assert_eq!(
            explicit_project(base, &archives, |_| None),
            PathBuf::from("/game/data.xp3")
        );
    }

    /// The host fills the engine's font role with the host's own default
    /// font: the default face supplies the metrics of a face name that
    /// resolves to nothing.
    ///
    /// The role is selected, not installed: the text service resolves it on
    /// its first use, so the face is there when the engine is asked for it.
    ///
    /// A host that provides none of its default font families has no default
    /// face to resolve; the test stops in that case.
    #[test]
    fn the_host_resolves_the_default_font() {
        let mut text = engine::text::TextEngine::new();
        text.set_host_faces(
            platform::default_font_families()
                .iter()
                .copied()
                .map(str::to_string)
                .collect(),
        );
        let default = text
            .default_face()
            .expect("the host resolved a default face");
        let expected = platform::default_font_families()
            .iter()
            .filter_map(|family| text.load_system_font(family).ok())
            .next();
        let Some(expected) = expected else {
            return;
        };
        assert_eq!(
            default, expected,
            "the default face must be the host's own default font"
        );
    }
}
