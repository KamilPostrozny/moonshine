//! The render-queue lock's controller: hold the client's render queue at a steady
//! depth by trimming the compositor's clock.
//!
//! The compositor runs on the host's crystal and the client's display on its
//! own. Apart, the frames the host sends drift against the display's vblank:
//! the client's queue of decoded frames waiting for vblank grows (latency) or
//! runs dry (a repeated frame, a stutter). A client that measures that queue
//! (the Aurora fork for the LG C1) reports it on the control stream as a
//! [`PhaseLockReport`], and [`PhaseLockController`] turns the reports into a
//! trim of the compositor's frame interval, in ppm: positive is a slower host,
//! which drains the queue, negative a faster one, which fills it.
//!
//! # The plant: the LG C1's `lxvo`
//!
//! On the LG C1 (`o20n`) the "crystal mismatch" is not tens of ppm. At every
//! stream start LG's `lxvo` driver sets its display clock's phase shift from
//! `(PTS - GSTC) * 300`, with the stream's PTS starting at 0 and GSTC the TV's
//! uptime, so `/proc/lxvo/vdisp/vsync` shows `i32PhaseShift` pinned at `+430`
//! (vdisp at 119.771 Hz, the host must slow by 1911 ppm) on about half the
//! starts and `-430` (120.230 Hz, the host must speed up by 1911 ppm) on the
//! rest. A normal display is within a few ppm.
//!
//! The queue depth the client reports (`NDL_DirectVideoGetRenderBufferLength`)
//! is not a continuous level either. As a function of the frames' arrival phase
//! against vdisp it is a periodic step between about 1 (0.94–1.00: a few
//! per cent of the vblanks find the queue empty even normally, up to a fifth on
//! a hard scene cut) and about 2 (1.92–2.00). Its edge from 2 to 1 as the host
//! slows is stable and razor sharp (0.3–0.6 ms, under a tenth of a frame,
//! wide), and the controller holds the arrival phase on it; the other edge is a
//! cycle slip, a frame dropped or repeated. The step has hysteresis:
//! with the host faster than vdisp the queue spends about 75 % of each cycle at
//! 2 (mean ≈ 1.70), with the host slower about 70 % at 1 (mean ≈ 1.25).
//!
//! # The controller
//!
//! A PI loop on the queue depth, in two stages. Both take the proportional
//! term on the raw report: the smoothed queue lags about 1.1 s, and with the
//! report's own 0.5 s that is over 90° of the C1's 4.4 s slip cycle at
//! −1911 ppm, enough to turn the term against the phase (live, v2 settled into
//! slipping half the time around −200 ppm on two of four −430 starts).
//!
//! 1. **Frequency acquisition.** While the phase slips through whole cycles a
//!    PI loop on the queue's deviation from the step's midpoint (`1.48` for a
//!    target of `1.15`, [`PhaseLockParams::mid_target`]) can still learn the
//!    clock offset: the hysteresis puts the cycle's mean above the midpoint when
//!    the host is fast and below it when it is slow. The integral term
//!    integrates the *raw* report, not the smoothed one, and around the
//!    midpoint, so the 1↔2 cycle carries no bias of its own (integrating
//!    `rq - 1.15` gains `+0.85` at 2 and loses only `-0.15` at 1, which winds
//!    the integrator up even when the host has to speed up). When the smoothed
//!    queue stays in a narrow band, on neither plateau, and the integrator's
//!    mean stops moving, the frequency is acquired ([`ACQ_SETTLED_SPAN`]).
//!    A scene cut's late first frame can trap this stage in an orbit, the
//!    slips locked to the cuts and the integrator swinging around a mean that
//!    no longer moves; the integrator then steps out of it ([`ORBIT_WINDOW`]).
//! 2. **Phase lock.** The setpoint ramps from where the queue sits down to the
//!    target ([`SETPOINT_RAMP_PER_SEC`], no step kick), and a gentler PI loop
//!    holds it there. The integral term integrates the smoothed error, clamped,
//!    so a scene cut's dip does not unlearn the clock offset, and the gains are
//!    low (`kp` 850, `ki` 80): on the sharp edge v2's (1600, 250) overshot onto
//!    the low plateau, unwound the integrator by about 150 ppm there and
//!    bounced back up to the high plateau. Only repeated cycle slips go back to
//!    stage 1: the queue, in raw blocks of half a second or more, changing
//!    between the plateaus four times in 15 s at a mean well above the target
//!    (sustained slips, [`SLIP_MIN_EDGES`]) or six times in 9 s (fast slips,
//!    [`FAST_SLIP_MIN_EDGES`]); a scene cut's short visit to the high plateau
//!    is neither. The
//!    smoothed queue cannot see a fast slip, and phase lock's own integrator
//!    winds the wrong way through one (a slow host slipping keeps the queue's
//!    mean above the target), so the integrator reaching its bound goes back
//!    to stage 1 as well: that catches the slips too fast for the blocks.
//!
//! The queue average weighs a report by the time it covers
//! ([`PhaseLockParams::ema_alpha`]), not by its samples, and the slip blocks
//! are cut by time too. The Aurora fork reports every 500 ms either way, but
//! with its diagnostics on a report holds every vblank (60 samples) and with
//! them off every 11th (5 or 6 samples), so a sample count says nothing about
//! the time a report spans. What the sample count does set is the noise: with
//! 11 samples a second the queue's 5 s means wander about ±0.15 frames around
//! the target, against about ±0.03 with 120.
//!
//! Guards around both stages:
//!
//! - **Warmup**: for [`PhaseLockParams::warmup`] after the first report the
//!   trim stays put, so the decoder priming its queue does not kick the loop.
//! - **Underrun guard**: only a real underrun (a large share of empty vblanks
//!   *and* a queue below the target) counts, not the few per cent of empty
//!   vblanks the C1 always shows. The trim is then held at or below the
//!   integrator (the learned clock offset, not zero: zero would be a 1911 ppm
//!   shock on a C1) and pushed below it in proportion. A report of a few
//!   samples needs a second in a row ([`UNDERRUN_SPARSE_REPORTS`]).
//! - **Sub-rate hold**: when the host sends fewer frames than the stream rate (a
//!   60 fps game on a 120 fps stream, a paused menu), the queue says nothing
//!   about the clocks, so the integrator is frozen and the output settles on it.
//!   A frequency already acquired stays acquired.
//! - **Timeout**: without reports for a while the trim returns smoothly to zero
//!   and the next report starts over, warmup included.
//!
//! Everything here is pure (no clock, no I/O): the control stream feeds it
//! reports, the sent-frame count and the time.

use std::collections::VecDeque;
use std::fmt;
use std::time::{Duration, Instant};

/// The input event type of a phase-lock report, in the Moonlight input event
/// type space (the `0x5500_xxxx` extension range).
pub(crate) const PHASE_LOCK_REPORT: u32 = 0x5500_0100;

/// The length of a version 1 report, event type included.
pub(crate) const REPORT_LEN: usize = 20;

/// The report version this host understands.
pub(crate) const REPORT_VERSION: u8 = 1;

/// `flags`: `rq_*` fields are valid.
pub(crate) const HAS_RENDER_QUEUE: u8 = 0x01;

/// `flags`: `vsync_phase_us` is valid.
pub(crate) const HAS_VSYNC_PHASE: u8 = 0x02;

/// Whether an input event is a phase-lock report (of any version or length).
pub(crate) fn is_phase_lock_report(event: &[u8]) -> bool {
	event
		.get(..4)
		.is_some_and(|kind| u32::from_le_bytes(kind.try_into().unwrap()) == PHASE_LOCK_REPORT)
}

/// One phase-lock report from the client: its render queue over the last
/// report interval.
///
/// Wire layout (little-endian, after the control stream's 4-byte big-endian
/// length prefix):
///
/// | Bytes | Field |
/// |---|---|
/// | 0..4 | `u32` event type, [`PHASE_LOCK_REPORT`] |
/// | 4 | `u8` version, [`REPORT_VERSION`] |
/// | 5 | `u8` flags, [`HAS_RENDER_QUEUE`] \| [`HAS_VSYNC_PHASE`] |
/// | 6..8 | `u16` samples (vblanks) the report covers |
/// | 8..12 | `u32` mean queue depth × 1000, `u32::MAX` if unavailable |
/// | 12..14 | `u16` minimum queue depth × 1000 |
/// | 14..16 | `u16` vblanks that found the queue empty, per mille |
/// | 16..20 | `i32` vsync phase in µs, `i32::MIN` if unavailable |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PhaseLockReport {
	pub flags: u8,
	pub sample_count: u16,
	pub rq_avg_milli: u32,
	pub rq_min_milli: u16,
	pub rq_zero_permille: u16,
	pub vsync_phase_us: i32,
}

/// Why an input event is not a usable phase-lock report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReportError {
	/// Shorter than [`REPORT_LEN`].
	Short(usize),
	/// Not a phase-lock event type.
	BadMagic(u32),
	/// A version this host does not know.
	UnknownVersion(u8),
}

impl fmt::Display for ReportError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Short(len) => write!(f, "{len} bytes, expected at least {REPORT_LEN}"),
			Self::BadMagic(kind) => write!(f, "event type {kind:#010x} is not a phase-lock report"),
			Self::UnknownVersion(version) => write!(f, "unknown version {version}"),
		}
	}
}

impl PhaseLockReport {
	/// Parse a report. Bytes past [`REPORT_LEN`] are ignored, so a later
	/// version 1 client may append fields.
	pub(crate) fn parse(event: &[u8]) -> Result<Self, ReportError> {
		if event.len() < 4 {
			return Err(ReportError::Short(event.len()));
		}
		let kind = u32::from_le_bytes(event[0..4].try_into().unwrap());
		if kind != PHASE_LOCK_REPORT {
			return Err(ReportError::BadMagic(kind));
		}
		if event.len() < REPORT_LEN {
			return Err(ReportError::Short(event.len()));
		}
		if event[4] != REPORT_VERSION {
			return Err(ReportError::UnknownVersion(event[4]));
		}
		Ok(Self {
			flags: event[5],
			sample_count: u16::from_le_bytes(event[6..8].try_into().unwrap()),
			rq_avg_milli: u32::from_le_bytes(event[8..12].try_into().unwrap()),
			rq_min_milli: u16::from_le_bytes(event[12..14].try_into().unwrap()),
			rq_zero_permille: u16::from_le_bytes(event[14..16].try_into().unwrap()),
			vsync_phase_us: i32::from_le_bytes(event[16..20].try_into().unwrap()),
		})
	}

	/// The report as the client sends it.
	#[cfg(test)]
	pub(crate) fn encode(&self) -> [u8; REPORT_LEN] {
		let mut event = [0u8; REPORT_LEN];
		event[0..4].copy_from_slice(&PHASE_LOCK_REPORT.to_le_bytes());
		event[4] = REPORT_VERSION;
		event[5] = self.flags;
		event[6..8].copy_from_slice(&self.sample_count.to_le_bytes());
		event[8..12].copy_from_slice(&self.rq_avg_milli.to_le_bytes());
		event[12..14].copy_from_slice(&self.rq_min_milli.to_le_bytes());
		event[14..16].copy_from_slice(&self.rq_zero_permille.to_le_bytes());
		event[16..20].copy_from_slice(&self.vsync_phase_us.to_le_bytes());
		event
	}

	/// Mean queue depth in frames, if the client measured it.
	pub(crate) fn rq_avg(&self) -> Option<f64> {
		(self.flags & HAS_RENDER_QUEUE != 0 && self.rq_avg_milli != u32::MAX)
			.then(|| f64::from(self.rq_avg_milli) / 1000.0)
	}

	/// Minimum queue depth in frames, if the client measured it.
	pub(crate) fn rq_min(&self) -> Option<f64> {
		(self.flags & HAS_RENDER_QUEUE != 0).then(|| f64::from(self.rq_min_milli) / 1000.0)
	}

	/// The share of vblanks that found the queue empty, `0.0..=1.0`.
	pub(crate) fn zero_fraction(&self) -> f64 {
		if self.flags & HAS_RENDER_QUEUE == 0 {
			return 0.0;
		}
		f64::from(self.rq_zero_permille.min(1000)) / 1000.0
	}

	/// The vsync phase in µs, if the client measured it.
	pub(crate) fn vsync_phase_us(&self) -> Option<i32> {
		(self.flags & HAS_VSYNC_PHASE != 0 && self.vsync_phase_us != i32::MIN).then_some(self.vsync_phase_us)
	}
}

/// The controller's tuning. [`Default`] is tuned for a 120 Hz LG C1.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PhaseLockParams {
	/// Queue depth to hold, in frames.
	pub target_rq: f64,
	/// Half-width of the lock band around the target, in frames; the state
	/// leaves [`LockState::Locked`] only at twice this.
	pub deadband: f64,
	/// Weight of the newest report in the queue depth average, for a report
	/// [`EMA_REFERENCE_DT`] after the previous one; a report sooner weighs
	/// less (`1 - (1 - ema_alpha)^(dt / EMA_REFERENCE_DT)`), so the average
	/// spans the same time (about 1.1 s) whatever the report interval and
	/// however many vblanks a report samples.
	pub ema_alpha: f64,
	/// Phase-lock proportional gain, ppm per frame of error.
	pub kp: f64,
	/// Phase-lock integral gain, ppm per frame of error per second.
	pub ki: f64,
	/// Frequency-acquisition proportional gain, ppm per frame of error.
	pub acq_kp: f64,
	/// Frequency-acquisition integral gain, ppm per frame of error per second.
	pub acq_ki: f64,
	/// The integrator's bound, ppm. Covers the C1's ±1911 ppm with margin.
	pub integrator_limit_ppm: f64,
	/// The output's bound, ppm.
	pub output_limit_ppm: i32,
	/// The most the output moves per report, ppm.
	pub max_slew_ppm_per_report: i32,
	/// The share of empty vblanks from which a report below the target counts
	/// as an underrun.
	pub underrun_zero_threshold: f64,
	/// The trim taken off per unit of empty-vblank share above
	/// [`Self::underrun_zero_threshold`] during an underrun, ppm.
	pub underrun_guard_ppm: f64,
	/// How long after the first report the trim stays put.
	pub warmup: Duration,
	/// The share of the stream rate the host must send for the queue to
	/// steer the clock.
	pub active_fps_ratio: f64,
	/// The fewest samples a report must cover to steer the clock.
	pub min_samples: u16,
	/// How long without a report before the trim returns to zero.
	pub telemetry_timeout: Duration,
	/// How fast the trim returns to zero after the timeout, ppm per second.
	pub timeout_decay_ppm_per_sec: f64,
}

impl Default for PhaseLockParams {
	fn default() -> Self {
		Self {
			target_rq: 1.15,
			deadband: 0.15,
			ema_alpha: 0.35,
			kp: 850.0,
			ki: 80.0,
			acq_kp: 1_100.0,
			acq_ki: 500.0,
			integrator_limit_ppm: 2_600.0,
			output_limit_ppm: 3_200,
			max_slew_ppm_per_report: 600,
			underrun_zero_threshold: 0.25,
			underrun_guard_ppm: 600.0,
			warmup: Duration::from_secs(2),
			active_fps_ratio: 0.95,
			min_samples: 3,
			telemetry_timeout: Duration::from_secs(5),
			timeout_decay_ppm_per_sec: 5_000.0,
		}
	}
}

impl PhaseLockParams {
	/// The defaults, holding the queue at `target_rq` frames.
	pub(crate) fn with_target_rq(target_rq: f64) -> Self {
		Self {
			target_rq,
			..Self::default()
		}
	}

	/// The frequency-acquisition setpoint: the midpoint of the queue's 1↔2 step
	/// around the target (`1.48` for a target of `1.15`), never below the
	/// target.
	pub(crate) fn mid_target(&self) -> f64 {
		(self.target_rq.floor() + 0.48).max(self.target_rq)
	}
}

/// The longest report gap the integrator credits, so a stall in the reports
/// does not land as one large step.
const MAX_INTEGRATION_STEP: Duration = Duration::from_secs(1);

/// The shortest window the sent-frame rate is measured over; reports closer
/// together than this reuse the previous measurement.
const MIN_FPS_WINDOW: Duration = Duration::from_millis(100);

/// State changes closer together than this are logged at debug, not info, so
/// a loop hovering at a boundary does not flood the log.
const STATE_LOG_INTERVAL: Duration = Duration::from_secs(5);

/// The report interval [`PhaseLockParams::ema_alpha`] is the weight for,
/// seconds (the Aurora fork's, diagnostics on or off).
const EMA_REFERENCE_DT: f64 = 0.5;

/// How far back the stage decisions look at the queue depth and the
/// integrator.
const HISTORY: Duration = Duration::from_secs(5);

/// The history frequency acquisition needs before it can end, and the fewest
/// reports in it.
const ACQ_MIN_HISTORY: Duration = Duration::from_millis(3_500);
const ACQ_MIN_REPORTS: usize = 6;

/// Frequency acquisition ends when, over the history, the integrator's mean
/// over the newer half of its samples differs from its mean over the older
/// half by less than [`ACQ_INTEGRATOR_DRIFT_PPM`], never touching its bound,
/// and the smoothed queue stayed within [`ACQ_SETTLED_SPAN`] frames,
/// continuously for [`ACQ_SETTLE`], with the queue at or above the target and
/// below the high plateau ([`SLIP_ABOVE_MID`] over the midpoint).
///
/// An integrator pinned at its bound does not drift, but it has not converged:
/// a start deep on the high plateau winds it to +2600 while the phase walks to
/// the edge, and ending there left it 500 ppm over, which phase lock's gentle
/// `ki` takes half a minute to unlearn. On the high plateau the phase can be
/// anywhere up to 0.7 frames from the edge, and the half-window means can
/// cancel over one slip cycle that fills the history (a dip in the middle):
/// ending there left the queue at 2 for 20 s.
///
/// The half-window means, not the endpoints: the integrator integrates the raw
/// report, so with the diagnostics off its endpoints carry the reports' noise
/// and can differ by more than the drift bound long after its mean settled. A
/// narrow queue alone is not enough either (v2 ended acquisition on it alone):
/// on the C1 it once ended acquisition with the integrator at -141 ppm of the
/// -1911 needed.
///
/// The target keeps acquisition from ending on the low plateau. The
/// queue sits as still there (about 0.95) as on the edge, but says nothing
/// about the phase, so the integrator can still be ~700 ppm short, and phase
/// lock, whose setpoint starts at the target and whose integrator takes a
/// clamped error, has too little authority to fetch it before the queue slips.
/// From the high plateau phase lock's error starts at about 0.5 frames, which
/// it recovers from quickly.
///
/// [`ACQ_SETTLED_SPAN`] leaves room for the smoothed queue's noise with 5 or 6
/// samples a report (the Aurora fork with its diagnostics off). At 0.55 a C1
/// at -1911 ppm failed v2's `c1_lock_sweep` lock check on 8 % of the starts
/// with the diagnostics off and 20 % with them on, at 0.7 on 2.5 % and 4 %;
/// looser still ends acquisition early enough to slip.
const ACQ_INTEGRATOR_DRIFT_PPM: f64 = 150.0;
const ACQ_SETTLED_SPAN: f64 = 0.7;
const ACQ_SETTLE: Duration = Duration::from_millis(1_500);

/// Phase lock goes back to frequency acquisition on repeated 1↔2 cycle slips,
/// which the queue's blocks show in one of two ways ([`CycleSlip`]).
///
/// The plateaus are Schmitt triggers on the blocks: a block at or above
/// [`SLIP_ABOVE_MID`] over the midpoint (1.78) is high, one at or below the
/// target (1.15) low, and one in between leaves the plateau as it was. The
/// C1's 1↔2 step is razor sharp (0.3–0.6 ms, under a tenth of a frame, wide),
/// so the phase lock rides its edge with the queue touching both plateaus' sides
/// now and then: one excursion from low to high and back is the loop
/// correcting, not a slip (13 of v2's 14 declared slips on the C1 had no phase
/// wrap).
///
/// Nor is a scene cut. After each one the encoder's CBR frames shrink by about
/// a tenth for half a second to a second, arrive about 0.5 ms (0.06 frames)
/// earlier, and cross the edge: the queue visits 1.85–1.95 for 0.5–1.0 s while
/// its mean stays at 1.12–1.18. With a cut every 5 s, v2.1's four plateau
/// changes in 12 s took two such visits for slips (three false slips in one
/// live run). So:
///
/// - **Sustained slips**: the high plateau takes [`SLIP_HIGH_CONSECUTIVE`]
///   high blocks in a row, the low one a single low block, and it fires on
///   [`SLIP_MIN_EDGES`] plateau changes within [`SLIP_WINDOW`] *with* the
///   blocks' mean over the window at least [`SLIP_MIN_MEAN_ABOVE_TARGET`] over
///   the target (1.24). A slow host slipping spends ~30 % of each cycle on the
///   high plateau and keeps the mean above that; the scene cuts' visits do not.
/// - **Fast slips**: single-block plateaus, [`FAST_SLIP_MIN_EDGES`] changes
///   within [`FAST_SLIP_WINDOW`], three full cycles in 9 s. A clock jump of
///   2500 ppm or more (`+1911 → -1911`) slips every ~2.2 s with ~0.65 s on the
///   high plateau, too short for two high blocks in a row; the scene cuts, 5 s
///   apart, make at most four changes in 9 s.
///
/// The blocks are raw report means, weighted by their samples, not the smoothed
/// queue: a fast slip averages out in the smoothed queue to a harmless-looking
/// 1.1–1.4 while the phase-lock integrator winds the wrong way, but a block
/// still sees the plateaus. A block spans reports covering at least
/// [`SLIP_BLOCK_DURATION`] and [`SLIP_BLOCK_MIN_SAMPLES`] samples: with the
/// Aurora fork's diagnostics on, every 500 ms report (60 samples) is one; with
/// them off (5 or 6 samples a report) about three reports make one, 1.5 s. A
/// cycle much faster than the blocks blurs into the dead band between the
/// thresholds, and the integrator's bound catches it instead.
const SLIP_ABOVE_MID: f64 = 0.30;
const SLIP_BLOCK_DURATION: Duration = Duration::from_millis(450);
const SLIP_BLOCK_MIN_SAMPLES: u32 = 15;
const SLIP_HIGH_CONSECUTIVE: u32 = 2;
const SLIP_WINDOW: Duration = Duration::from_secs(15);
const SLIP_MIN_EDGES: usize = 4;
const SLIP_MIN_MEAN_ABOVE_TARGET: f64 = 0.09;
const FAST_SLIP_WINDOW: Duration = Duration::from_secs(9);
const FAST_SLIP_MIN_EDGES: usize = 6;

/// Frequency acquisition steps its integrator out of a slip orbit
/// ([`OrbitBreaker`]).
///
/// Live on a C1 at -1911 ppm, each 5 s scene cut's first frame (230 to
/// 275 KB) arrived 4 to 7 ms, half a frame or more, late, and whenever the
/// phase was past the middle of its cycle that slipped the queue early, deep
/// onto the high plateau. With the integrator near -244 ppm the natural slip
/// period is 5 s as well, and the cuts injection-locked the slips: the queue
/// spent ~2.5 s of each cut high and ~2 s low, the integral over each cycle
/// cancelled, and the integrator orbited -200..-330 ppm, 850 to 1100 ppm from
/// peak to peak, without converging for 20 to 25 s and more.
///
/// The breaker watches the raw blocks as the cycle-slip detector does: a
/// plateau takes [`SLIP_HIGH_CONSECUTIVE`] blocks in a row, or one block of
/// [`ORBIT_LONG_BLOCK`] or longer (the Aurora fork's diagnostics off, ~1.5 s
/// blocks). After [`ORBIT_MIN_EDGES`] plateau changes within [`ORBIT_WINDOW`],
/// with that window's history spanning [`ORBIT_MIN_HISTORY`] in
/// [`ORBIT_MIN_REPORTS`] reports, the integrator swinging
/// [`ORBIT_MIN_INTEGRATOR_SPAN_PPM`] or more without decaying between the older
/// and newer halves of the window ([`ORBIT_MIN_NEWER_SPAN_RATIO`]) and its
/// half-window means less than [`ORBIT_MAX_INTEGRATOR_DRIFT_PPM`] apart, the
/// smoothed queue swinging [`ORBIT_MIN_RQ_SPAN`] or more, the integrator never
/// at its bound and centred within [`ORBIT_MAX_CENTER_PPM`] of zero,
/// acquisition is stalled in an orbit and the integrator steps
/// [`ORBIT_STEP_PPM`] from its mean, out of the injection-locked band. The
/// centre bound keeps the breaker off an integrator that already reached the
/// C1's ±1911 ppm and is ringing down, and the non-decay check keeps it off an
/// integrator ringing down near zero.
///
/// The first step goes negative unless the mean is above
/// [`ORBIT_NEGATIVE_BIAS_PPM`]: a late frame slips the queue the way a host
/// too slow does, so it only traps a display that needs the host faster.
/// A second orbit in the same acquisition steps the other way.
const ORBIT_WINDOW: Duration = Duration::from_secs(14);
const ORBIT_MIN_HISTORY: Duration = Duration::from_secs(9);
const ORBIT_MIN_REPORTS: usize = 12;
const ORBIT_MIN_EDGES: usize = 3;
const ORBIT_LONG_BLOCK: Duration = Duration::from_millis(1_200);
const ORBIT_MIN_INTEGRATOR_SPAN_PPM: f64 = 750.0;
const ORBIT_MIN_NEWER_SPAN_PPM: f64 = 550.0;
const ORBIT_MIN_NEWER_SPAN_RATIO: f64 = 0.70;
const ORBIT_MAX_INTEGRATOR_DRIFT_PPM: f64 = 250.0;
const ORBIT_MIN_RQ_SPAN: f64 = 0.65;
const ORBIT_MAX_CENTER_PPM: f64 = 900.0;
const ORBIT_STEP_PPM: f64 = 1_150.0;
const ORBIT_NEGATIVE_BIAS_PPM: f64 = 100.0;

/// An underrun in a report of fewer than [`UNDERRUN_SINGLE_REPORT_MIN_SAMPLES`]
/// samples counts only on [`UNDERRUN_SPARSE_REPORTS`] reports in a row. With
/// the Aurora fork's diagnostics off a report holds 5 or 6 samples, so two or
/// three empty vblanks (333 to 500 per mille) happen by chance on about one
/// report in 55; live, each made a one-report underrun guard.
const UNDERRUN_SINGLE_REPORT_MIN_SAMPLES: u16 = 12;
const UNDERRUN_SPARSE_REPORTS: u32 = 2;

/// How fast the phase-lock setpoint moves to the target, frames per second.
const SETPOINT_RAMP_PER_SEC: f64 = 0.15;

/// The phase-lock integrator integrates the error clamped to this, frames.
const PHASE_ERROR_CLAMP: f64 = 0.25;

/// What the controller is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LockState {
	/// No report yet.
	Idle,
	/// Warming up, acquiring the frequency, or approaching the target from
	/// outside the lock band.
	Acquiring,
	/// Phase-locked inside the lock band; the integrator tracks the clock
	/// offset.
	Locked,
	/// The client's queue ran dry; the trim is held below the integrator.
	Underrun,
	/// The host sends below the stream rate, or the report carries no queue:
	/// the integrator is frozen and the output settles on it.
	SubRateHold,
	/// No report for [`PhaseLockParams::telemetry_timeout`]: returning to the
	/// nominal cadence.
	TimedOut,
}

impl fmt::Display for LockState {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::Idle => "idle",
			Self::Acquiring => "acquiring",
			Self::Locked => "locked",
			Self::Underrun => "underrun guard",
			Self::SubRateHold => "sub-rate hold",
			Self::TimedOut => "timed out, returning to nominal",
		})
	}
}

/// The phase-lock controller. See the module documentation.
#[derive(Debug, Clone)]
pub(crate) struct PhaseLockController {
	params: PhaseLockParams,
	/// The stream's frame rate.
	stream_fps: f64,
	state: LockState,
	/// Stage 1 (frequency acquisition) when set, stage 2 (phase lock) when not.
	freq_acq: bool,
	/// The phase-lock setpoint, ramping from where frequency acquisition left
	/// the queue to the target.
	setpoint: f64,
	/// Smoothed queue depth; `None` until a steering report, and after a hold.
	rq_smooth: Option<f64>,
	/// Integrator, ppm.
	integrator: f64,
	/// Output, ppm (kept fractional so the timeout ramp is smooth).
	output: f64,
	/// When the first report arrived (since the start or the last timeout).
	first_report_at: Option<Instant>,
	/// When the last report arrived.
	last_report_at: Option<Instant>,
	/// The smoothed queue during frequency acquisition, over the last
	/// [`HISTORY`].
	recent_rq: VecDeque<(Instant, f64)>,
	/// The integrator during frequency acquisition, over the last [`HISTORY`].
	recent_integrator: VecDeque<(Instant, f64)>,
	/// The cycle-slip detector's state during phase lock.
	slip: SlipDetector,
	/// The slip-orbit breaker's state during frequency acquisition.
	orbit: OrbitBreaker,
	/// Reports in a row that showed an underrun.
	underrun_streak: u32,
	/// The block being filled: the queue depth summed over its samples, their
	/// count, and the seconds its reports span.
	block: (f64, u32, f64),
	/// Since when frequency acquisition's end condition has held.
	settled_since: Option<Instant>,
	/// The sent-frame count and time the frame rate is measured from.
	frames_mark: Option<(u64, Instant)>,
	/// The last measured sent-frame rate.
	delivered_fps: Option<f64>,
	/// When the timeout ramp last ran.
	last_decay_at: Option<Instant>,
	/// When a state change was last logged at info.
	last_state_log: Option<Instant>,
}

impl PhaseLockController {
	pub(crate) fn new(params: PhaseLockParams, stream_fps: f64) -> Self {
		Self {
			params,
			stream_fps: if stream_fps.is_finite() && stream_fps > 0.0 {
				stream_fps
			} else {
				60.0
			},
			state: LockState::Idle,
			freq_acq: true,
			setpoint: params.mid_target(),
			rq_smooth: None,
			integrator: 0.0,
			output: 0.0,
			first_report_at: None,
			last_report_at: None,
			recent_rq: VecDeque::new(),
			recent_integrator: VecDeque::new(),
			slip: SlipDetector::default(),
			orbit: OrbitBreaker::default(),
			underrun_streak: 0,
			block: (0.0, 0, 0.0),
			settled_since: None,
			frames_mark: None,
			delivered_fps: None,
			last_decay_at: None,
			last_state_log: None,
		}
	}

	/// The trim to apply, in ppm.
	pub(crate) fn interval_ppm(&self) -> i32 {
		self.output.round() as i32
	}

	#[cfg(test)]
	pub(crate) fn state(&self) -> LockState {
		self.state
	}

	#[cfg(test)]
	pub(crate) fn integrator_ppm(&self) -> f64 {
		self.integrator
	}

	#[cfg(test)]
	pub(crate) fn acquiring_frequency(&self) -> bool {
		self.freq_acq
	}

	fn mode(&self) -> &'static str {
		if self.freq_acq { "freq_acq" } else { "phase_lock" }
	}

	/// Take one report, with the frames sent so far, at `now`. Returns the trim.
	pub(crate) fn on_report(&mut self, report: &PhaseLockReport, frames_sent: u64, now: Instant) -> i32 {
		let dt = self
			.last_report_at
			.map(|last| now.saturating_duration_since(last).min(MAX_INTEGRATION_STEP))
			.unwrap_or_default()
			.as_secs_f64();
		self.last_report_at = Some(now);
		self.last_decay_at = None;
		let first_report_at = *self.first_report_at.get_or_insert(now);
		let warming_up = now.saturating_duration_since(first_report_at) < self.params.warmup;
		let delivered_fps = self.measure_fps(frames_sent, now);

		let rq = report.rq_avg();
		let steering = match (rq, delivered_fps) {
			(Some(rq), Some(fps))
				if report.sample_count >= self.params.min_samples
					&& fps >= self.params.active_fps_ratio * self.stream_fps =>
			{
				Some(rq)
			},
			_ => None,
		};

		let next_state = match steering {
			Some(rq) if !warming_up => self.steer(rq, report.zero_fraction(), report.sample_count, dt, now),
			Some(_) => {
				// The decoder is still priming its queue.
				self.hold();
				LockState::Acquiring
			},
			None => {
				self.hold();
				// The first report only starts the frame-rate measurement.
				if delivered_fps.is_none() && rq.is_some() {
					LockState::Acquiring
				} else {
					LockState::SubRateHold
				}
			},
		};
		self.set_state(next_state, now);

		tracing::debug!(
			rq_avg = rq,
			rq_smooth = self.rq_smooth,
			rq_min = report.rq_min(),
			zero_permille = report.rq_zero_permille,
			samples = report.sample_count,
			vsync_phase_us = report.vsync_phase_us(),
			delivered_fps = delivered_fps.map(|fps| (fps * 10.0).round() / 10.0),
			ppm = self.interval_ppm(),
			integrator_ppm = self.integrator.round() as i64,
			mode = self.mode(),
			setpoint = (self.setpoint * 1000.0).round() / 1000.0,
			state = %self.state,
			"phase lock report"
		);
		self.interval_ppm()
	}

	/// Advance the clock without a report: after the telemetry timeout, return
	/// the trim to zero. Returns the trim.
	pub(crate) fn tick(&mut self, now: Instant) -> i32 {
		let Some(last) = self.last_report_at else {
			return self.interval_ppm();
		};
		if now.saturating_duration_since(last) < self.params.telemetry_timeout {
			return self.interval_ppm();
		}
		if self.state != LockState::TimedOut {
			tracing::info!(
				"Phase lock: no report for {:?}; returning to the nominal cadence from {} ppm",
				self.params.telemetry_timeout,
				self.interval_ppm()
			);
			self.state = LockState::TimedOut;
			self.last_state_log = Some(now);
			self.rq_smooth = None;
			self.integrator = 0.0;
			self.frames_mark = None;
			self.delivered_fps = None;
			self.first_report_at = None;
			self.freq_acq = true;
			self.setpoint = self.params.mid_target();
			self.underrun_streak = 0;
			self.clear_history();
		}
		let since = self
			.last_decay_at
			.map_or(Duration::ZERO, |at| now.saturating_duration_since(at));
		self.last_decay_at = Some(now);
		let step = self.params.timeout_decay_ppm_per_sec * since.as_secs_f64();
		self.output = if self.output > 0.0 {
			(self.output - step).max(0.0)
		} else {
			(self.output + step).min(0.0)
		};
		self.interval_ppm()
	}

	/// The sent-frame rate since the last measurement, or the previous one when
	/// the window is too short; `None` before there is a window.
	fn measure_fps(&mut self, frames_sent: u64, now: Instant) -> Option<f64> {
		match self.frames_mark {
			None => {
				self.frames_mark = Some((frames_sent, now));
				self.delivered_fps = None;
			},
			Some((frames, at)) => {
				let window = now.saturating_duration_since(at);
				if window >= MIN_FPS_WINDOW {
					let fps = frames_sent.saturating_sub(frames) as f64 / window.as_secs_f64();
					self.delivered_fps = Some(fps);
					self.frames_mark = Some((frames_sent, now));
				}
			},
		}
		self.delivered_fps
	}

	/// One closed-loop step on a queue depth of `rq` over `samples` samples with
	/// `zero` of them empty, `dt` seconds after the previous report.
	fn steer(&mut self, rq: f64, zero: f64, samples: u16, dt: f64, now: Instant) -> LockState {
		let p = self.params;
		let mid = p.mid_target();
		let alpha = if dt > 0.0 {
			1.0 - (1.0 - p.ema_alpha).powf(dt / EMA_REFERENCE_DT)
		} else {
			p.ema_alpha
		};
		let smooth = match self.rq_smooth {
			Some(smooth) => smooth + alpha * (rq - smooth),
			None => rq,
		};
		self.rq_smooth = Some(smooth);
		let underrun = if zero >= p.underrun_zero_threshold && smooth < p.target_rq {
			self.underrun_streak = self.underrun_streak.saturating_add(1);
			samples >= UNDERRUN_SINGLE_REPORT_MIN_SAMPLES || self.underrun_streak >= UNDERRUN_SPARSE_REPORTS
		} else {
			self.underrun_streak = 0;
			false
		};

		if self.freq_acq {
			push_recent(&mut self.recent_rq, now, smooth);
			if self.frequency_acquired(smooth, now) {
				self.freq_acq = false;
				self.setpoint = smooth.clamp(p.target_rq, mid);
				self.clear_history();
				tracing::info!(
					integrator_ppm = self.integrator.round() as i64,
					rq_smooth = (smooth * 1000.0).round() / 1000.0,
					"Phase lock: frequency acquired; locking the phase"
				);
			}
		} else if let Some(slip) = self.cycle_slip(rq, samples, dt, now) {
			self.freq_acq = true;
			self.clear_history();
			let integrator_ppm = self.integrator.round() as i64;
			match slip {
				CycleSlip::Sustained { edges, mean } => tracing::info!(
					integrator_ppm,
					"Phase lock: sustained cycle slips, the queue changed plateau {edges} times in {SLIP_WINDOW:?} at a \
					 mean of {mean:.2}; acquiring the frequency again"
				),
				CycleSlip::Fast { edges } => tracing::info!(
					integrator_ppm,
					"Phase lock: fast cycle slips, the queue changed plateau {edges} times in {FAST_SLIP_WINDOW:?}; \
					 acquiring the frequency again"
				),
			}
		} else if self.integrator.abs() >= p.integrator_limit_ppm {
			self.freq_acq = true;
			self.clear_history();
			tracing::info!(
				integrator_ppm = self.integrator.round() as i64,
				"Phase lock: the integrator wound up to its bound; acquiring the frequency again"
			);
		}

		// Both stages take the proportional term on the raw report: the
		// average lags about 1.1 s, which on the C1's 4.4 s slip cycle at
		// -1911 ppm is over 90°, enough to turn it against the phase.
		let mut wanted = if self.freq_acq {
			// Integrate the raw report around the step's midpoint: no EMA lag
			// and no 1↔2 asymmetry.
			self.integrate(p.acq_ki * (rq - mid) * dt, underrun);
			push_recent(&mut self.recent_integrator, now, self.integrator);
			if let Some(OrbitStep {
				to_ppm,
				edges,
				span_ppm,
			}) = self.slip_orbit(rq, smooth, samples, dt, now)
			{
				let from_ppm = self.integrator.round() as i64;
				self.integrator = to_ppm;
				self.recent_rq.clear();
				self.recent_integrator.clear();
				self.settled_since = None;
				let (to_ppm, span_ppm) = (to_ppm.round() as i64, span_ppm.round() as i64);
				tracing::info!(
					from_ppm,
					to_ppm,
					edges,
					span_ppm,
					"Phase lock: acquisition stalled in a slip orbit; stepping the integrator"
				);
			}
			p.acq_kp * (rq - mid) + self.integrator
		} else {
			let ramp = SETPOINT_RAMP_PER_SEC * dt;
			self.setpoint += (p.target_rq - self.setpoint).clamp(-ramp, ramp);
			let error = smooth - self.setpoint;
			self.integrate(p.ki * error.clamp(-PHASE_ERROR_CLAMP, PHASE_ERROR_CLAMP) * dt, underrun);
			p.kp * (rq - self.setpoint) + self.integrator
		};
		if underrun {
			// Hold at or below the learned clock offset, not zero: on a display
			// 1911 ppm off, zero would be a 1911 ppm shock.
			wanted = wanted.min(self.integrator) - p.underrun_guard_ppm * (zero - p.underrun_zero_threshold);
		}
		self.slew_towards(wanted);

		let error = (smooth - p.target_rq).abs();
		if underrun {
			LockState::Underrun
		} else if !self.freq_acq
			&& (error <= p.deadband || (self.state == LockState::Locked && error <= 2.0 * p.deadband))
		{
			LockState::Locked
		} else {
			LockState::Acquiring
		}
	}

	/// Add `step` to the integrator, within its bound, unless the output is
	/// saturated that way or the queue runs dry and the step is upwards.
	fn integrate(&mut self, step: f64, underrun: bool) {
		let limit = f64::from(self.params.output_limit_ppm);
		let saturated = (self.output >= limit && step > 0.0) || (self.output <= -limit && step < 0.0);
		if saturated || (underrun && step > 0.0) {
			return;
		}
		let bound = self.params.integrator_limit_ppm;
		self.integrator = (self.integrator + step).clamp(-bound, bound);
	}

	/// Whether frequency acquisition's end condition has held for
	/// [`ACQ_SETTLE`].
	fn frequency_acquired(&mut self, smooth: f64, now: Instant) -> bool {
		let settled = match span_and_range(&self.recent_rq) {
			Some((history, lo, hi))
				if smooth >= self.params.target_rq
					&& smooth < self.params.mid_target() + SLIP_ABOVE_MID
					&& history >= ACQ_MIN_HISTORY
					&& self.recent_rq.len() >= ACQ_MIN_REPORTS =>
			{
				hi - lo < ACQ_SETTLED_SPAN && self.integrator_drift() < ACQ_INTEGRATOR_DRIFT_PPM
			},
			_ => false,
		};
		if !settled {
			self.settled_since = None;
			return false;
		}
		let since = *self.settled_since.get_or_insert(now);
		now.saturating_duration_since(since) >= ACQ_SETTLE
	}

	/// How far the integrator's mean over the newer half of its history is from
	/// its mean over the older half, ppm; infinite before the history spans
	/// [`ACQ_MIN_HISTORY`] in [`ACQ_MIN_REPORTS`] samples, and while it touches
	/// the integrator's bound.
	fn integrator_drift(&self) -> f64 {
		let recent = &self.recent_integrator;
		let spanned = match (recent.front(), recent.back()) {
			(Some(&(since, _)), Some(&(at, _))) => at.saturating_duration_since(since) >= ACQ_MIN_HISTORY,
			_ => false,
		};
		let bound = self.params.integrator_limit_ppm;
		if !spanned || recent.len() < ACQ_MIN_REPORTS || recent.iter().any(|&(_, value)| value.abs() >= bound) {
			return f64::INFINITY;
		}
		let half = recent.len() / 2;
		let mean = |values: &mut dyn Iterator<Item = f64>, n: usize| values.sum::<f64>() / n as f64;
		let older = mean(&mut recent.iter().take(half).map(|&(_, value)| value), half);
		let newer = mean(
			&mut recent.iter().skip(half).map(|&(_, value)| value),
			recent.len() - half,
		);
		(newer - older).abs()
	}

	/// Add a report of `rq` over `samples` samples, `dt` seconds after the
	/// previous one, to the blocks; on a completed block, whether the blocks
	/// show repeated 1↔2 cycle slips, sustained or fast.
	fn cycle_slip(&mut self, rq: f64, samples: u16, dt: f64, now: Instant) -> Option<CycleSlip> {
		let (block, _) = add_to_block(&mut self.block, rq, samples, dt)?;

		let p = self.params;
		let high = block >= p.mid_target() + SLIP_ABOVE_MID;
		let low = block <= p.target_rq;
		let slip = &mut self.slip;

		// Sustained slips: two high blocks in a row for the high plateau, the
		// mean over the window well above the target.
		slip.high_block_streak = if high { slip.high_block_streak + 1 } else { 0 };
		let plateau = if slip.high_block_streak >= SLIP_HIGH_CONSECUTIVE {
			Some(true)
		} else if low {
			Some(false)
		} else {
			None
		};
		schmitt_edge(&mut slip.last_plateau, plateau, &mut slip.recent_slip_edges, now);
		prune_edges(&mut slip.recent_slip_edges, now, SLIP_WINDOW);
		push_recent_within(&mut slip.recent_blocks, now, block, SLIP_WINDOW);
		let edges = slip.recent_slip_edges.len();
		let mean = slip.recent_blocks.iter().map(|&(_, block)| block).sum::<f64>() / slip.recent_blocks.len() as f64;
		if edges >= SLIP_MIN_EDGES && mean >= p.target_rq + SLIP_MIN_MEAN_ABOVE_TARGET {
			return Some(CycleSlip::Sustained { edges, mean });
		}

		// Fast slips: single blocks, more changes in a shorter window.
		let plateau = if high {
			Some(true)
		} else if low {
			Some(false)
		} else {
			None
		};
		schmitt_edge(
			&mut slip.last_fast_plateau,
			plateau,
			&mut slip.recent_fast_slip_edges,
			now,
		);
		prune_edges(&mut slip.recent_fast_slip_edges, now, FAST_SLIP_WINDOW);
		let edges = slip.recent_fast_slip_edges.len();
		(edges >= FAST_SLIP_MIN_EDGES).then_some(CycleSlip::Fast { edges })
	}

	/// Add a report of `rq` over `samples` samples, `dt` seconds after the
	/// previous one, with the smoothed queue at `smooth`, to the slip-orbit
	/// breaker; on a completed block, where to step the integrator if
	/// frequency acquisition is stalled in a slip orbit (see [`ORBIT_WINDOW`]).
	fn slip_orbit(&mut self, rq: f64, smooth: f64, samples: u16, dt: f64, now: Instant) -> Option<OrbitStep> {
		let p = self.params;
		let orbit = &mut self.orbit;
		push_recent_within(&mut orbit.recent_integrator, now, self.integrator, ORBIT_WINDOW);
		push_recent_within(&mut orbit.recent_rq, now, smooth, ORBIT_WINDOW);
		let (block, block_secs) = add_to_block(&mut orbit.block, rq, samples, dt)?;

		// A plateau takes two blocks in a row, or one long block.
		if block >= p.mid_target() + SLIP_ABOVE_MID {
			orbit.high_streak += 1;
			orbit.low_streak = 0;
		} else if block <= p.target_rq {
			orbit.low_streak += 1;
			orbit.high_streak = 0;
		} else {
			orbit.high_streak = 0;
			orbit.low_streak = 0;
		}
		let need = if block_secs >= ORBIT_LONG_BLOCK.as_secs_f64() {
			1
		} else {
			SLIP_HIGH_CONSECUTIVE
		};
		let plateau = if orbit.high_streak >= need {
			Some(true)
		} else if orbit.low_streak >= need {
			Some(false)
		} else {
			None
		};
		schmitt_edge(&mut orbit.last_plateau, plateau, &mut orbit.recent_edges, now);
		prune_edges(&mut orbit.recent_edges, now, ORBIT_WINDOW);
		let edges = orbit.recent_edges.len();
		if edges < ORBIT_MIN_EDGES {
			return None;
		}

		let recent = &orbit.recent_integrator;
		let (history, lo, hi) = span_and_range(recent)?;
		let bound = p.integrator_limit_ppm;
		if history < ORBIT_MIN_HISTORY
			|| recent.len() < ORBIT_MIN_REPORTS
			|| recent.iter().any(|&(_, value)| value.abs() >= bound - 1.0)
		{
			return None;
		}
		let mean =
			|values: &[(Instant, f64)]| values.iter().map(|&(_, value)| value).sum::<f64>() / values.len() as f64;
		let span = |values: &[(Instant, f64)]| {
			let (lo, hi) = values.iter().fold((f64::MAX, f64::MIN), |(lo, hi), &(_, value)| {
				(lo.min(value), hi.max(value))
			});
			hi - lo
		};
		let values = recent.iter().copied().collect::<Vec<_>>();
		let (older, newer) = values.split_at(values.len() / 2);
		let center = mean(&values);
		let span_ppm = hi - lo;
		let older_span = span(older);
		let newer_span = span(newer);
		let (_, rq_lo, rq_hi) = span_and_range(&orbit.recent_rq)?;
		if center.abs() >= ORBIT_MAX_CENTER_PPM
			|| span_ppm < ORBIT_MIN_INTEGRATOR_SPAN_PPM
			|| newer_span < ORBIT_MIN_NEWER_SPAN_PPM
			|| newer_span < older_span * ORBIT_MIN_NEWER_SPAN_RATIO
			|| rq_hi - rq_lo < ORBIT_MIN_RQ_SPAN
			|| (mean(newer) - mean(older)).abs() >= ORBIT_MAX_INTEGRATOR_DRIFT_PPM
		{
			return None;
		}

		// Away from the last step, else negative unless clearly positive.
		let sign = if orbit.last_step_sign != 0.0 {
			-orbit.last_step_sign
		} else if center <= ORBIT_NEGATIVE_BIAS_PPM {
			-1.0
		} else {
			1.0
		};
		*orbit = OrbitBreaker {
			last_step_sign: sign,
			..OrbitBreaker::default()
		};
		Some(OrbitStep {
			to_ppm: (center + sign * ORBIT_STEP_PPM).clamp(-bound, bound),
			edges,
			span_ppm,
		})
	}

	/// No usable queue measurement: freeze the integrator and settle the
	/// output on it. The stage stays: a frequency acquired stays acquired.
	fn hold(&mut self) {
		self.rq_smooth = None;
		self.underrun_streak = 0;
		self.clear_history();
		self.slew_towards(self.integrator);
	}

	fn clear_history(&mut self) {
		self.recent_rq.clear();
		self.recent_integrator.clear();
		self.slip = SlipDetector::default();
		self.orbit = OrbitBreaker::default();
		self.block = (0.0, 0, 0.0);
		self.settled_since = None;
	}

	/// Move the output towards `wanted`, by at most the slew limit and within
	/// the output bound.
	fn slew_towards(&mut self, wanted: f64) {
		let limit = f64::from(self.params.output_limit_ppm);
		let slew = f64::from(self.params.max_slew_ppm_per_report);
		let wanted = wanted.round().clamp(-limit, limit);
		self.output = (self.output + (wanted - self.output).clamp(-slew, slew)).clamp(-limit, limit);
	}

	fn set_state(&mut self, state: LockState, now: Instant) {
		if state == self.state {
			return;
		}
		let previous = std::mem::replace(&mut self.state, state);
		let quiet = self
			.last_state_log
			.is_some_and(|at| now.saturating_duration_since(at) < STATE_LOG_INTERVAL);
		if quiet {
			tracing::debug!(
				ppm = self.interval_ppm(),
				integrator_ppm = self.integrator.round() as i64,
				mode = self.mode(),
				"Phase lock: {previous} -> {state}"
			);
		} else {
			self.last_state_log = Some(now);
			tracing::info!(
				rq_smooth = self.rq_smooth.map(|rq| (rq * 1000.0).round() / 1000.0),
				ppm = self.interval_ppm(),
				integrator_ppm = self.integrator.round() as i64,
				mode = self.mode(),
				"Phase lock: {previous} -> {state}"
			);
		}
	}
}

/// Append `value` at `now` and drop what is older than [`HISTORY`].
fn push_recent(recent: &mut VecDeque<(Instant, f64)>, now: Instant, value: f64) {
	push_recent_within(recent, now, value, HISTORY);
}

/// Append `value` at `now` and drop what is older than `window`.
fn push_recent_within(recent: &mut VecDeque<(Instant, f64)>, now: Instant, value: f64, window: Duration) {
	recent.push_back((now, value));
	while recent
		.front()
		.is_some_and(|&(at, _)| now.saturating_duration_since(at) > window)
	{
		recent.pop_front();
	}
}

/// Add a report of `rq` over `samples` samples, `dt` seconds after the previous
/// one, to `block` (the queue depth summed over its samples, their count, and
/// the seconds its reports span). Once it covers [`SLIP_BLOCK_DURATION`] and
/// [`SLIP_BLOCK_MIN_SAMPLES`], empty it and return its mean queue depth and
/// its seconds.
fn add_to_block(block: &mut (f64, u32, f64), rq: f64, samples: u16, dt: f64) -> Option<(f64, f64)> {
	block.0 += rq * f64::from(samples);
	block.1 += u32::from(samples);
	block.2 += dt;
	if block.2 < SLIP_BLOCK_DURATION.as_secs_f64() || block.1 < SLIP_BLOCK_MIN_SAMPLES {
		return None;
	}
	let (sum, count, seconds) = std::mem::take(block);
	Some((sum / f64::from(count), seconds))
}

/// Repeated 1↔2 cycle slips during phase lock, as the queue's blocks show them
/// (see [`SLIP_ABOVE_MID`]).
#[derive(Debug, Clone, Copy, PartialEq)]
enum CycleSlip {
	/// `edges` plateau changes (two high blocks in a row for high) within
	/// [`SLIP_WINDOW`], with the blocks' mean over it `mean`.
	Sustained { edges: usize, mean: f64 },
	/// `edges` single-block plateau changes within [`FAST_SLIP_WINDOW`].
	Fast { edges: usize },
}

/// The cycle-slip detector's two Schmitt triggers on the queue's blocks.
#[derive(Debug, Clone, Default)]
struct SlipDetector {
	/// Sustained slips: the plateau the blocks were last on, `Some(true)` high
	/// (after [`SLIP_HIGH_CONSECUTIVE`] high blocks), `Some(false)` low.
	last_plateau: Option<bool>,
	/// High blocks in a row.
	high_block_streak: u32,
	/// When the sustained trigger changed plateau, over the last
	/// [`SLIP_WINDOW`].
	recent_slip_edges: VecDeque<Instant>,
	/// The blocks over the last [`SLIP_WINDOW`].
	recent_blocks: VecDeque<(Instant, f64)>,
	/// Fast slips: the plateau the last block on either plateau was on.
	last_fast_plateau: Option<bool>,
	/// When the fast trigger changed plateau, over the last
	/// [`FAST_SLIP_WINDOW`].
	recent_fast_slip_edges: VecDeque<Instant>,
}

/// The slip-orbit breaker's state during frequency acquisition (see
/// [`ORBIT_WINDOW`]).
#[derive(Debug, Clone, Default)]
struct OrbitBreaker {
	/// The integrator over the last [`ORBIT_WINDOW`].
	recent_integrator: VecDeque<(Instant, f64)>,
	/// The smoothed queue over the last [`ORBIT_WINDOW`].
	recent_rq: VecDeque<(Instant, f64)>,
	/// The block being filled, as [`PhaseLockController`]'s.
	block: (f64, u32, f64),
	/// High blocks in a row.
	high_streak: u32,
	/// Low blocks in a row.
	low_streak: u32,
	/// The plateau the blocks were last on, `Some(true)` high.
	last_plateau: Option<bool>,
	/// When the blocks changed plateau, over the last [`ORBIT_WINDOW`].
	recent_edges: VecDeque<Instant>,
	/// The direction of the last step in this acquisition, `±1.0`, or `0.0`
	/// before the first.
	last_step_sign: f64,
}

/// Where the slip-orbit breaker steps the integrator, and what it saw.
#[derive(Debug, Clone, Copy, PartialEq)]
struct OrbitStep {
	/// The integrator's new value, ppm.
	to_ppm: f64,
	/// Plateau changes within [`ORBIT_WINDOW`].
	edges: usize,
	/// The integrator's swing over the window, ppm.
	span_ppm: f64,
}

/// A Schmitt trigger's step: move `last` to `plateau` if it is on one, and
/// record `now` in `edges` when that changes an earlier plateau.
fn schmitt_edge(last: &mut Option<bool>, plateau: Option<bool>, edges: &mut VecDeque<Instant>, now: Instant) {
	if plateau.is_some() && plateau != *last {
		if last.is_some() {
			edges.push_back(now);
		}
		*last = plateau;
	}
}

/// Drop the edges older than `window`.
fn prune_edges(edges: &mut VecDeque<Instant>, now: Instant, window: Duration) {
	while edges
		.front()
		.is_some_and(|&at| now.saturating_duration_since(at) > window)
	{
		edges.pop_front();
	}
}

/// How long `recent` spans, and its lowest and highest value; `None` when empty.
fn span_and_range(recent: &VecDeque<(Instant, f64)>) -> Option<(Duration, f64, f64)> {
	let (&(first, _), &(last, _)) = (recent.front()?, recent.back()?);
	let (lo, hi) = recent.iter().fold((f64::MAX, f64::MIN), |(lo, hi), &(_, value)| {
		(lo.min(value), hi.max(value))
	});
	Some((last.saturating_duration_since(first), lo, hi))
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::ops::RangeInclusive;

	const FPS: f64 = 120.0;
	const REPORT_EVERY: Duration = Duration::from_millis(250);

	/// The defaults without the warmup, for the short synthetic runs.
	fn no_warmup() -> PhaseLockParams {
		PhaseLockParams {
			warmup: Duration::ZERO,
			..PhaseLockParams::default()
		}
	}

	fn report(rq: f64, zero_permille: u16) -> PhaseLockReport {
		PhaseLockReport {
			flags: HAS_RENDER_QUEUE,
			sample_count: 30,
			rq_avg_milli: (rq * 1000.0).round() as u32,
			rq_min_milli: (rq * 1000.0).round().min(f64::from(u16::MAX)) as u16,
			rq_zero_permille: zero_permille,
			vsync_phase_us: i32::MIN,
		}
	}

	/// A controller fed one report at full rate, so the next report steers
	/// (once the warmup is over).
	fn primed(params: PhaseLockParams) -> (PhaseLockController, Instant, u64) {
		let mut controller = PhaseLockController::new(params, FPS);
		let t0 = Instant::now();
		assert_eq!(controller.on_report(&report(params.target_rq, 0), 0, t0), 0);
		(controller, t0, 0)
	}

	/// A continuous render queue: the host adds frames at the stream rate
	/// slowed by the trim, the display takes them at the stream rate sped up
	/// by its crystal's offset.
	struct Plant {
		rq: f64,
		/// How much faster the display's crystal runs, ppm.
		drift_ppm: f64,
	}

	impl Plant {
		/// Run for one report interval at `ppm`, in 1 ms steps; returns the
		/// report the client would send.
		fn run(&mut self, ppm: i32, interval: Duration) -> PhaseLockReport {
			let steps = interval.as_millis() as u32;
			let h = 0.001;
			let (mut sum, mut min, mut zero) = (0.0, f64::MAX, 0u32);
			for _ in 0..steps {
				self.rq = (self.rq - FPS * (f64::from(ppm) + self.drift_ppm) * 1e-6 * h).max(0.0);
				sum += self.rq;
				min = min.min(self.rq);
				zero += u32::from(self.rq <= 0.0);
			}
			let avg = sum / f64::from(steps);
			PhaseLockReport {
				flags: HAS_RENDER_QUEUE,
				sample_count: (FPS * interval.as_secs_f64()) as u16,
				rq_avg_milli: (avg * 1000.0).round() as u32,
				rq_min_milli: (min * 1000.0).round() as u16,
				rq_zero_permille: (zero * 1000 / steps) as u16,
				vsync_phase_us: i32::MIN,
			}
		}
	}

	/// Close the loop for `seconds`, reporting every [`REPORT_EVERY`]. Returns
	/// the queue depth after each report.
	fn simulate(
		controller: &mut PhaseLockController,
		plant: &mut Plant,
		start: Instant,
		frames: &mut u64,
		seconds: f64,
	) -> (Vec<f64>, Instant) {
		let reports = (seconds / REPORT_EVERY.as_secs_f64()).round() as u32;
		let per_report = (FPS * REPORT_EVERY.as_secs_f64()) as u64;
		let mut now = start;
		let mut trace = Vec::new();
		let mut ppm = controller.interval_ppm();
		for _ in 0..reports {
			let report = plant.run(ppm, REPORT_EVERY);
			now += REPORT_EVERY;
			*frames += per_report;
			ppm = controller.on_report(&report, *frames, now);
			trace.push(plant.rq);
		}
		(trace, now)
	}

	#[test]
	fn a_report_round_trips() {
		let report = PhaseLockReport {
			flags: HAS_RENDER_QUEUE | HAS_VSYNC_PHASE,
			sample_count: 30,
			rq_avg_milli: 1_234,
			rq_min_milli: 1_000,
			rq_zero_permille: 7,
			vsync_phase_us: -1_250,
		};
		let event = report.encode();
		assert!(is_phase_lock_report(&event));
		assert_eq!(event[0..4], [0x00, 0x01, 0x00, 0x55]);
		assert_eq!(PhaseLockReport::parse(&event), Ok(report));
		assert_eq!(report.rq_avg(), Some(1.234));
		assert_eq!(report.rq_min(), Some(1.0));
		assert_eq!(report.zero_fraction(), 0.007);
		assert_eq!(report.vsync_phase_us(), Some(-1_250));
		// Trailing bytes from a later client are ignored.
		let mut longer = event.to_vec();
		longer.extend([0xAA; 8]);
		assert_eq!(PhaseLockReport::parse(&longer), Ok(report));
	}

	#[test]
	fn unavailable_fields_read_as_none() {
		let report = PhaseLockReport {
			flags: HAS_RENDER_QUEUE,
			sample_count: 0,
			rq_avg_milli: u32::MAX,
			rq_min_milli: 0,
			rq_zero_permille: 2_000,
			vsync_phase_us: i32::MIN,
		};
		assert_eq!(report.rq_avg(), None);
		assert_eq!(report.vsync_phase_us(), None);
		assert_eq!(report.zero_fraction(), 1.0, "per mille is capped at 1000");
		let no_queue = PhaseLockReport { flags: 0, ..report };
		assert_eq!(no_queue.rq_min(), None);
		assert_eq!(no_queue.zero_fraction(), 0.0);
	}

	#[test]
	fn a_short_report_is_rejected() {
		let event = report(1.2, 0).encode();
		assert_eq!(PhaseLockReport::parse(&event[..19]), Err(ReportError::Short(19)));
		assert_eq!(PhaseLockReport::parse(&event[..2]), Err(ReportError::Short(2)));
		assert!(is_phase_lock_report(&event[..4]));
		assert!(!is_phase_lock_report(&event[..3]));
	}

	#[test]
	fn another_event_type_is_rejected() {
		let mut event = report(1.2, 0).encode();
		event[0..4].copy_from_slice(&0x5500_0001u32.to_le_bytes());
		assert!(!is_phase_lock_report(&event));
		assert_eq!(PhaseLockReport::parse(&event), Err(ReportError::BadMagic(0x5500_0001)));
	}

	#[test]
	fn an_unknown_version_is_rejected() {
		let mut event = report(1.2, 0).encode();
		event[4] = 2;
		assert!(is_phase_lock_report(&event));
		assert_eq!(PhaseLockReport::parse(&event), Err(ReportError::UnknownVersion(2)));
	}

	#[test]
	fn the_defaults_and_the_midpoint() {
		let params = PhaseLockParams::with_target_rq(1.15);
		assert!((params.mid_target() - 1.48).abs() < 1e-9);
		assert_eq!(params.warmup, Duration::from_secs(2));
		assert!(params.integrator_limit_ppm > 1_911.0 && params.output_limit_ppm > 1_911);
		// A target above the midpoint is its own midpoint.
		assert_eq!(PhaseLockParams::with_target_rq(1.6).mid_target(), 1.6);
		assert!((PhaseLockParams::with_target_rq(2.1).mid_target() - 2.48).abs() < 1e-9);
	}

	#[test]
	fn a_deep_queue_slows_the_host() {
		let (mut controller, t0, _) = primed(no_warmup());
		let ppm = controller.on_report(&report(1.72, 0), 30, t0 + REPORT_EVERY);
		assert!(ppm > 0, "rq above the target must slow the host, got {ppm}");
		let (mut controller, t0, _) = primed(no_warmup());
		let ppm = controller.on_report(&report(0.6, 0), 30, t0 + REPORT_EVERY);
		assert!(ppm < 0, "rq below the target must speed the host up, got {ppm}");
	}

	#[test]
	fn the_warmup_holds_the_trim() {
		let params = PhaseLockParams::default();
		let (mut controller, t0, mut frames) = primed(params);
		let mut now = t0;
		while now + REPORT_EVERY < t0 + params.warmup {
			now += REPORT_EVERY;
			frames += 30;
			assert_eq!(controller.on_report(&report(2.5, 400), frames, now), 0);
			assert_eq!(controller.state(), LockState::Acquiring);
			assert_eq!(controller.integrator_ppm(), 0.0);
		}
		now += REPORT_EVERY;
		frames += 30;
		assert!(controller.on_report(&report(2.5, 0), frames, now) > 0);
		assert!(controller.integrator_ppm() > 0.0);
	}

	#[test]
	fn a_deep_queue_drains_to_the_target_without_running_dry() {
		let params = no_warmup();
		let (mut controller, t0, mut frames) = primed(params);
		let mut plant = Plant {
			rq: 1.72,
			drift_ppm: 0.0,
		};
		let (trace, _) = simulate(&mut controller, &mut plant, t0, &mut frames, 120.0);
		// The gains are tuned for the C1's steep 1↔2 edge; on this gentle,
		// continuous queue the loop is underdamped, but it never comes near
		// running dry.
		let min = trace.iter().copied().fold(f64::MAX, f64::min);
		assert!(min >= 0.85, "overshot to rq {min:.3}: {trace:.3?}");
		// Through the midpoint, frequency acquired, down the ramp, and held:
		// in the lock band for the last 10 s.
		let band = (params.target_rq - params.deadband)..=(params.target_rq + params.deadband);
		assert!(
			trace[trace.len() - 40..].iter().all(|rq| band.contains(rq)),
			"not held in the band: {trace:.3?}"
		);
		assert!(!controller.acquiring_frequency());
		assert_eq!(controller.state(), LockState::Locked);
		assert!(controller.interval_ppm().abs() < 100, "{}", controller.interval_ppm());
		let last = *trace.last().unwrap();
		assert!((last - params.target_rq).abs() < 0.02, "settled at {last:.4}");
	}

	#[test]
	fn the_integrator_learns_the_crystal_offset() {
		let params = no_warmup();
		for drift_ppm in [40.0, -40.0, 1_911.0, -1_911.0] {
			let (mut controller, t0, mut frames) = primed(params);
			let mut plant = Plant {
				rq: params.target_rq,
				drift_ppm,
			};
			let (trace, _) = simulate(&mut controller, &mut plant, t0, &mut frames, 140.0);
			assert!(
				!controller.acquiring_frequency(),
				"{drift_ppm} ppm: frequency never acquired"
			);
			let min = trace.iter().copied().fold(f64::MAX, f64::min);
			assert!(min > 0.5, "{drift_ppm} ppm drift ran the queue down to {min:.3}");
			let learned = -controller.integrator_ppm();
			assert!(
				(learned - drift_ppm).abs() < 5.0 + 0.02 * drift_ppm.abs(),
				"{drift_ppm} ppm drift, integrator {:.1}",
				controller.integrator_ppm()
			);
			// And the trim cancels the drift.
			let trim = f64::from(controller.interval_ppm());
			assert!(
				(trim + drift_ppm).abs() < 5.0 + 0.005 * drift_ppm.abs(),
				"{drift_ppm} ppm drift, trim {trim}"
			);
			let last = *trace.last().unwrap();
			assert!((last - params.target_rq).abs() < 0.01, "settled at {last:.4}");
		}
	}

	#[test]
	fn an_underrun_speeds_the_host_and_does_not_wind_the_integrator_up() {
		let params = no_warmup();
		let (mut controller, t0, mut frames) = primed(params);
		let mut now = t0;
		// Build up a positive integrator above the midpoint.
		for _ in 0..40 {
			now += REPORT_EVERY;
			frames += 30;
			controller.on_report(&report(1.60, 0), frames, now);
		}
		let integrator = controller.integrator_ppm();
		assert!(integrator > 0.0 && controller.interval_ppm() > 0);
		// The queue falls below the target and a third of the vblanks find it
		// empty: a real underrun.
		let mut underruns = 0;
		for _ in 0..12 {
			now += REPORT_EVERY;
			frames += 30;
			let before = controller.integrator_ppm();
			let ppm = f64::from(controller.on_report(&report(0.7, 333), frames, now));
			if controller.state() == LockState::Underrun {
				underruns += 1;
				let after = controller.integrator_ppm();
				assert!(after <= before, "the integrator grew: {before} -> {after}");
				// Below the learned offset by the guard, not at zero.
				let guard = params.underrun_guard_ppm * (0.333 - params.underrun_zero_threshold);
				assert!(ppm <= after - guard + 1.0, "{ppm} ppm with integrator {after:.0}");
			}
		}
		assert!(underruns >= 8, "{underruns} underruns");
		assert!(controller.integrator_ppm() < integrator);
	}

	#[test]
	fn scene_cut_zeros_are_not_an_underrun() {
		let params = no_warmup();
		// A few per cent up to a sixth of the vblanks empty, queue on the low
		// plateau: what the C1 shows normally and on a hard cut.
		for zero_permille in [50, 100, 150] {
			let (mut controller, t0, _) = primed(params);
			let mut now = t0;
			for n in 1..=20 {
				now += REPORT_EVERY;
				controller.on_report(&report(0.95, zero_permille), 30 * n, now);
				assert_ne!(controller.state(), LockState::Underrun, "{zero_permille} per mille");
			}
		}
		// Many empty vblanks with the queue above the target: a cut on the
		// high plateau.
		let (mut controller, t0, _) = primed(params);
		let mut now = t0;
		for n in 1..=20 {
			now += REPORT_EVERY;
			controller.on_report(&report(1.6, 300), 30 * n, now);
			assert_ne!(controller.state(), LockState::Underrun);
		}
		assert!(controller.interval_ppm() > 0);
	}

	#[test]
	fn a_single_sparse_report_with_two_zeros_is_not_an_underrun() {
		// With the diagnostics off a report holds 5 or 6 samples, and two or
		// three of them empty happen by chance: one such report is not an
		// underrun, two in a row are. A report of many samples counts at once.
		let params = no_warmup();
		let (mut controller, t0, mut frames) = primed(params);
		let mut now = t0;
		let mut send = |controller: &mut PhaseLockController, rq: f64, zero_permille: u16, sample_count: u16| {
			now += REPORT_EVERY;
			frames += 30;
			let report = PhaseLockReport {
				sample_count,
				..report(rq, zero_permille)
			};
			controller.on_report(&report, frames, now);
			controller.state()
		};
		assert_ne!(send(&mut controller, 0.5, 500, 6), LockState::Underrun);
		assert_ne!(send(&mut controller, params.target_rq, 0, 6), LockState::Underrun);
		assert_ne!(send(&mut controller, 0.67, 333, 6), LockState::Underrun);
		assert_eq!(send(&mut controller, 0.67, 333, 6), LockState::Underrun);
		assert_ne!(send(&mut controller, params.target_rq, 0, 6), LockState::Underrun);
		assert_eq!(send(&mut controller, 0.7, 333, 60), LockState::Underrun);
	}

	#[test]
	fn a_sub_rate_stream_freezes_the_integrator_and_holds_the_trim() {
		let params = no_warmup();
		let (mut controller, t0, mut frames) = primed(params);
		let mut plant = Plant {
			rq: params.target_rq,
			drift_ppm: 40.0,
		};
		let (_, mut now) = simulate(&mut controller, &mut plant, t0, &mut frames, 140.0);
		let learned = controller.integrator_ppm();
		assert!(learned < -20.0, "{learned}");
		assert!(!controller.acquiring_frequency());
		// A 60 fps game on the 120 fps stream: the queue is mostly empty.
		for _ in 0..40 {
			now += REPORT_EVERY;
			frames += 15;
			controller.on_report(&report(0.2, 500), frames, now);
			assert_eq!(controller.integrator_ppm(), learned, "the integrator moved");
			assert_eq!(controller.state(), LockState::SubRateHold);
			assert!(controller.interval_ppm() >= learned.round() as i32 - 10);
		}
		assert_eq!(controller.interval_ppm(), learned.round() as i32);
		// The frequency stays acquired.
		assert!(!controller.acquiring_frequency());
		// Too few samples hold as well.
		now += REPORT_EVERY;
		frames += 30;
		let few = PhaseLockReport {
			sample_count: 2,
			..report(0.2, 0)
		};
		controller.on_report(&few, frames, now);
		assert_eq!(controller.state(), LockState::SubRateHold);
		assert_eq!(controller.integrator_ppm(), learned);
	}

	#[test]
	fn the_trim_returns_to_zero_without_reports() {
		let params = no_warmup();
		let (mut controller, t0, _) = primed(params);
		let mut now = t0;
		for n in 1..=6 {
			now += REPORT_EVERY;
			controller.on_report(&report(2.5, 0), 30 * n, now);
		}
		let held = controller.interval_ppm();
		assert!(held > 1_000, "{held}");
		let last = now;
		assert_eq!(controller.tick(last + Duration::from_millis(4_990)), held);
		let mut previous = held;
		let mut t = last + params.telemetry_timeout;
		while t < last + params.telemetry_timeout + Duration::from_secs(3) {
			let ppm = controller.tick(t);
			assert!(
				ppm <= previous && previous - ppm <= 100,
				"{previous} -> {ppm}: not smooth"
			);
			previous = ppm;
			t += Duration::from_millis(10);
		}
		assert_eq!(controller.interval_ppm(), 0);
		assert_eq!(controller.state(), LockState::TimedOut);
		assert_eq!(controller.integrator_ppm(), 0.0);
		assert_eq!(controller.rq_smooth, None);
		assert_eq!(controller.first_report_at, None);
		assert!(controller.acquiring_frequency());
	}

	#[test]
	fn the_output_is_slew_limited_and_clamped() {
		let params = no_warmup();
		let (mut controller, t0, _) = primed(params);
		let mut now = t0;
		let mut outputs = Vec::new();
		for n in 1..=7 {
			now += REPORT_EVERY;
			outputs.push(controller.on_report(&report(4.0, 0), 30 * n, now));
		}
		assert_eq!(outputs, vec![600, 1_200, 1_800, 2_400, 3_000, 3_200, 3_200]);
		let mut previous = *outputs.last().unwrap();
		let mut lowest = previous;
		for n in 8..=40 {
			now += REPORT_EVERY;
			let ppm = controller.on_report(&report(0.0, 1_000), 30 * n, now);
			assert!((ppm - previous).abs() <= 600, "{previous} -> {ppm}");
			assert!(ppm.abs() <= 3_200);
			assert!(controller.integrator_ppm().abs() <= params.integrator_limit_ppm);
			previous = ppm;
			lowest = lowest.min(ppm);
		}
		assert_eq!(lowest, -3_200);
	}

	#[test]
	fn the_first_report_only_starts_the_measurement() {
		let mut controller = PhaseLockController::new(PhaseLockParams::default(), FPS);
		assert_eq!(controller.state(), LockState::Idle);
		assert_eq!(controller.tick(Instant::now() + Duration::from_secs(60)), 0);
		assert_eq!(controller.on_report(&report(2.5, 0), 1_000, Instant::now()), 0);
		assert_eq!(controller.state(), LockState::Acquiring);
	}

	/// The LG C1's render queue as live testing measured it in
	/// `/proc/lxvo/vdisp/vsync`: a function of the frames' arrival phase against
	/// vdisp, not a level.
	///
	/// `phase` is the arrival phase in frame periods, growing as the host runs
	/// slower than vdisp. Below [`StepPlant::EDGE`] (plus arrival jitter) a
	/// vblank finds 2 frames queued, above it 1: the stable edge. Past
	/// [`StepPlant::SLIP_LATE`] the queue slips a frame (a repeat, 1 → 2),
	/// below [`StepPlant::SLIP_EARLY`] the other way (a drop, 2 → 1). The
	/// slips' hysteresis gives the measured cycle means: 75 % at 2 with the host
	/// faster, 70 % at 1 with it slower. A few per cent of the vblanks find a
	/// frame late (one fewer queued, 0 on the low plateau), a fifth during a
	/// scene cut every 5 s.
	struct StepPlant {
		phase: f64,
		shape: StepShape,
		/// How far a scene cut moves the frames' arrival towards the high
		/// plateau, frame periods, and for how long after the cut, seconds.
		cut_shift: (f64, f64),
		/// How late a scene cut's first, large frame arrives, frame periods:
		/// past [`StepShape::slip_late`] it slips the queue a frame (a repeat).
		cut_spike: f64,
		/// When the first scene cut comes, seconds (then every
		/// [`StepPlant::CUT_EVERY`]).
		cut_offset: f64,
		/// Cycle slips so far.
		slips: u32,
		vblanks: u64,
		rng: u64,
	}

	/// The parts of [`StepPlant`] the live C1 varies in.
	#[derive(Clone, Copy)]
	struct StepShape {
		/// Arrival jitter, frame periods: the edge is `±3 × jitter` wide.
		jitter: f64,
		/// The phase past which the queue slips a frame (1 → 2).
		slip_late: f64,
	}

	/// The step the defaults were tuned on: jitter ±0.15 frames (about
	/// ±1.25 ms at 120 Hz), slipping 0.7 frames past the edge.
	const SOFT_EDGE: StepShape = StepShape {
		jitter: 0.05,
		slip_late: 1.2,
	};

	/// The real C1's edge, as sharp as live testing of v2 measured it: 0.3 to
	/// 0.6 ms, 0.04 to 0.07 frames, wide.
	const SHARP_EDGE: StepShape = StepShape {
		jitter: 0.015,
		slip_late: 1.2,
	};

	/// Sharper still, with the slip only 0.58 frames past the edge: little room
	/// for the phase lock to overshoot the edge on the low side.
	const NARROW_EDGE: StepShape = StepShape {
		jitter: 0.010,
		slip_late: 1.08,
	};

	impl StepPlant {
		const EDGE: f64 = 0.5;
		const SLIP_EARLY: f64 = -0.25;
		const LATE: f64 = 0.045;
		const CUT_LATE: f64 = 0.2;
		const CUT_EVERY: f64 = 5.0;
		const CUT_LENGTH: f64 = 0.5;

		fn new(shape: StepShape, start_high: bool, seed: u64) -> Self {
			Self {
				phase: if start_high { 0.15 } else { 0.85 },
				shape,
				cut_shift: (0.0, 0.0),
				cut_spike: 0.0,
				cut_offset: 0.0,
				slips: 0,
				vblanks: 0,
				rng: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
			}
		}

		/// xorshift64*, uniform in `0..1`.
		fn uniform(&mut self) -> f64 {
			self.rng ^= self.rng >> 12;
			self.rng ^= self.rng << 25;
			self.rng ^= self.rng >> 27;
			(self.rng.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
		}

		fn seconds(&self) -> f64 {
			self.vblanks as f64 / FPS
		}

		/// One vblank with the host trimmed by `ppm` against a display that
		/// needs `drift_ppm` (`+1911` for the C1's `i32PhaseShift = +430`,
		/// vdisp at 119.771 Hz): the queue depth it finds.
		fn vblank(&mut self, ppm: i32, drift_ppm: f64) -> u32 {
			let since_cut = (self.seconds() - self.cut_offset).rem_euclid(Self::CUT_EVERY);
			self.phase += (f64::from(ppm) - drift_ppm) * 1e-6;
			if self.phase > self.shape.slip_late {
				self.phase -= 1.0;
				self.slips += 1;
			} else if self.phase < Self::SLIP_EARLY {
				self.phase += 1.0;
				self.slips += 1;
			} else if self.cut_spike > 0.0
				&& since_cut < 1.0 / FPS
				&& self.phase + self.cut_spike > self.shape.slip_late
			{
				// The cut's large first frame arrives too late for its vblank.
				self.phase -= 1.0;
				self.slips += 1;
			}
			let jitter = (self.uniform() + self.uniform() + self.uniform() - 1.5) * 2.0 * self.shape.jitter;
			let shift = if since_cut < self.cut_shift.1 {
				self.cut_shift.0
			} else {
				0.0
			};
			let depth = if self.phase + jitter - shift < Self::EDGE { 2 } else { 1 };
			let late = if since_cut < Self::CUT_LENGTH {
				Self::CUT_LATE
			} else {
				Self::LATE
			};
			self.vblanks += 1;
			depth - u32::from(self.uniform() < late)
		}
	}

	/// The vblanks a report of the Aurora fork covers: 500 ms at 120 Hz,
	/// diagnostics on or off (`PHASE_LOCK_REPORT_INTERVAL_MS`).
	const REPORT_VBLANKS: u32 = 60;
	/// With its diagnostics on, every vblank is a sample (60 a report).
	const DIAG_ON: u64 = 1;
	/// And off, every 11th (`PHASE_LOCK_SAMPLE_INTERVAL_FRAMES`): 5 or 6 a
	/// report.
	const DIAG_OFF: u64 = 11;

	struct C1Run {
		/// Each vblank's queue depth.
		depths: Vec<u32>,
		/// Slips by the start of each second.
		slips: Vec<u32>,
		/// When frequency acquisition last ended.
		acquired_at: Option<f64>,
		/// When phase lock went back to frequency acquisition.
		reacquired_at: Vec<f64>,
		controller: PhaseLockController,
	}

	impl C1Run {
		/// The mean queue depth over each `window` seconds from `from` on.
		fn window_means(&self, from: f64, window: f64) -> Vec<f64> {
			let (from, window) = ((from * FPS) as usize, (window * FPS) as usize);
			self.depths[from..]
				.chunks_exact(window)
				.map(|depths| depths.iter().sum::<u32>() as f64 / depths.len() as f64)
				.collect()
		}
	}

	/// `seconds` of the C1 under the default controller, with the display
	/// needing `drift_ppm(t)`, reporting every [`REPORT_VBLANKS`] the queue
	/// depth at every `stride`-th vblank, as the Aurora fork does
	/// ([`DIAG_ON`], [`DIAG_OFF`]; the stride runs on across reports).
	fn run_c1(drift_ppm: impl Fn(f64) -> f64, start_high: bool, stride: u64, seed: u64, seconds: f64) -> C1Run {
		run_c1_shaped(SOFT_EDGE, drift_ppm, start_high, stride, seed, seconds)
	}

	/// [`run_c1`] on a step of the given `shape`.
	fn run_c1_shaped(
		shape: StepShape,
		drift_ppm: impl Fn(f64) -> f64,
		start_high: bool,
		stride: u64,
		seed: u64,
		seconds: f64,
	) -> C1Run {
		run_c1_with(shape, C1Path::DIRECT, drift_ppm, start_high, stride, seed, seconds)
	}

	/// What the stream does between the controller and the C1's queue, beyond
	/// the step itself.
	#[derive(Clone, Copy)]
	struct C1Path {
		/// After each scene cut the encoder's CBR frames shrink for a while and
		/// arrive earlier: by this many frame periods, for this many seconds.
		cut_shift: (f64, f64),
		/// How late each scene cut's first, large frame arrives, frame periods
		/// ([`StepPlant::cut_spike`]).
		cut_spike: f64,
		/// When the first scene cut comes, seconds.
		cut_offset: f64,
		/// The vblanks a new trim takes to reach the display's queue.
		delay_vblanks: usize,
	}

	impl C1Path {
		const DIRECT: Self = Self {
			cut_shift: (0.0, 0.0),
			cut_spike: 0.0,
			cut_offset: 0.0,
			delay_vblanks: 0,
		};
	}

	/// [`run_c1_shaped`] through `path`.
	fn run_c1_with(
		shape: StepShape,
		path: C1Path,
		drift_ppm: impl Fn(f64) -> f64,
		start_high: bool,
		stride: u64,
		seed: u64,
		seconds: f64,
	) -> C1Run {
		let mut controller = PhaseLockController::new(PhaseLockParams::default(), FPS);
		let mut plant = StepPlant::new(shape, start_high, seed);
		plant.cut_shift = path.cut_shift;
		plant.cut_spike = path.cut_spike;
		plant.cut_offset = path.cut_offset;
		// The trims on their way to the display, oldest first.
		let mut in_flight: VecDeque<i32> = std::iter::repeat_n(0, path.delay_vblanks).collect();
		let t0 = Instant::now();
		let (mut depths, mut slips, mut acquired_at, mut reacquired_at) = (Vec::new(), Vec::new(), None, Vec::new());
		let (mut frames, mut ppm) = (0u64, 0);
		while plant.seconds() < seconds {
			let (mut n, mut sum, mut min, mut zero) = (0u32, 0, u32::MAX, 0);
			for _ in 0..REPORT_VBLANKS {
				if plant.vblanks.is_multiple_of(FPS as u64) {
					slips.push(plant.slips);
				}
				let sampled = plant.vblanks.is_multiple_of(stride);
				in_flight.push_back(ppm);
				let applied = in_flight.pop_front().unwrap_or(ppm);
				let depth = plant.vblank(applied, drift_ppm(plant.seconds()));
				depths.push(depth);
				if sampled {
					n += 1;
					sum += depth;
					min = min.min(depth);
					zero += u32::from(depth == 0);
				}
			}
			frames += u64::from(REPORT_VBLANKS);
			let report = PhaseLockReport {
				flags: HAS_RENDER_QUEUE,
				sample_count: n as u16,
				rq_avg_milli: sum * 1000 / n,
				rq_min_milli: (min * 1000) as u16,
				rq_zero_permille: (zero * 1000 / n) as u16,
				vsync_phase_us: i32::MIN,
			};
			let was_acquiring = controller.acquiring_frequency();
			ppm = controller.on_report(&report, frames, t0 + Duration::from_secs_f64(plant.seconds()));
			match (was_acquiring, controller.acquiring_frequency()) {
				(true, false) => acquired_at = Some(plant.seconds()),
				(false, true) => reacquired_at.push(plant.seconds()),
				_ => {},
			}
		}
		C1Run {
			depths,
			slips,
			acquired_at,
			reacquired_at,
			controller,
		}
	}

	/// How closely a run reporting every `stride`-th vblank holds the queue
	/// from 30 s on: the band every 5 s mean (one scene cut each) stays in, and
	/// how far the mean of them all may be from the target.
	///
	/// With 120 samples a second the 5 s means stay within about ±0.03 of the
	/// target. With 11 ([`DIAG_OFF`]) a 5 s mean holds 55 samples of a queue
	/// that is 1 or 2, and the loop follows that noise: the means wander about
	/// ±0.15 whatever the gains (a pure P loop at twice the gain wanders as
	/// much), so the band only says the queue never sits on a plateau for 5 s,
	/// and the overall mean says it is not biased.
	fn steady_band(stride: u64) -> (RangeInclusive<f64>, f64) {
		if stride == DIAG_ON {
			(1.05..=1.32, 0.05)
		} else {
			(0.93..=1.65, 0.08)
		}
	}

	/// Whether a run reporting every `stride`-th vblank locked: frequency
	/// acquired and kept, the integrator within 150 ppm of the drift, the queue
	/// from 30 s on held as [`steady_band`] says, at most two slips and no
	/// return to frequency acquisition from 30 s to 90 s. `Err` says why not.
	fn check_lock(run: &C1Run, drift_ppm: f64, stride: u64) -> Result<String, String> {
		check_lock_from(run, drift_ppm, stride, 30)
	}

	/// [`check_lock`] with the steady state from `from` seconds on.
	fn check_lock_from(run: &C1Run, drift_ppm: f64, stride: u64, from: usize) -> Result<String, String> {
		let acquired_at = run.acquired_at.ok_or("frequency never acquired")?;
		if run.controller.acquiring_frequency() {
			return Err(format!("back in acquisition (last acquired at {acquired_at:.1} s)"));
		}
		let integrator = run.controller.integrator_ppm();
		if (integrator - drift_ppm).abs() > 150.0 {
			return Err(format!("integrator {integrator:.0} ppm"));
		}
		let (band, mean_tolerance) = steady_band(stride);
		let means = run.window_means(from as f64, 5.0);
		if let Some((n, mean)) = means.iter().enumerate().find(|(_, m)| !band.contains(*m)) {
			return Err(format!(
				"rq {mean:.3} at {} s (acquired at {acquired_at:.1} s)",
				from + 5 * n
			));
		}
		let mean = means.iter().sum::<f64>() / means.len() as f64;
		if (mean - PhaseLockParams::default().target_rq).abs() > mean_tolerance {
			return Err(format!("rq {mean:.3} on average from {from} s"));
		}
		let slips = run.slips[89] - run.slips[from];
		if slips > 2 {
			return Err(format!("{slips} slips in steady state"));
		}
		if let Some(at) = run.reacquired_at.iter().find(|&&at| at >= from as f64) {
			return Err(format!("back to acquisition at {at:.1} s in steady state"));
		}
		let (lo, hi) = means
			.iter()
			.fold((f64::MAX, f64::MIN), |(lo, hi), m| (lo.min(*m), hi.max(*m)));
		Ok(format!(
			"acquired at {acquired_at:.1} s, integrator {integrator:.0} ppm, rq {lo:.3}..{hi:.3} (mean {mean:.3}), {slips} slips in steady state"
		))
	}

	#[test]
	fn the_c1_step_plant_locks() {
		let mut seed = 1;
		for drift_ppm in [1_911.0, -1_911.0, -1.0] {
			for (reports, stride) in [("diagON", DIAG_ON), ("diagOFF", DIAG_OFF)] {
				for start_high in [true, false] {
					seed += 1;
					let case = format!(
						"{drift_ppm:+} ppm, {reports}, {}",
						if start_high { "startHi" } else { "startLo" }
					);
					let run = run_c1(|_| drift_ppm, start_high, stride, seed, 90.0);
					match check_lock(&run, drift_ppm, stride) {
						Ok(summary) => println!("{case}: {summary}"),
						Err(why) => panic!("{case}: {why}"),
					}
				}
			}
		}
	}

	#[test]
	fn a_c1_cycle_slip_goes_back_to_frequency_acquisition() {
		// Locked on +1911 ppm, then the display's clock jumps to -1911 ppm (a
		// stand-in for anything the phase lock cannot hold): the queue slips
		// whole cycles, about one every 2 s, the controller acquires the
		// frequency again and locks. With the diagnostics on the blocks see the
		// slips within seconds (5 s here). With them off a block spans 1.5 s
		// and blurs a 2 s slip into the band between the plateaus, and the
		// integrator, winding the wrong way at a phase-lock `ki` of 80, reaches
		// its bound only after about 95 s; acquiring from there takes about
		// 45 s.
		for (stride, back_by, check_from) in [(DIAG_ON, 50.0, 100.0), (DIAG_OFF, 150.0, 210.0)] {
			let drift = |t: f64| if t < 40.0 { 1_911.0 } else { -1_911.0 };
			let run = run_c1(drift, true, stride, 7, check_from + 30.0);
			let back_at = run.reacquired_at.iter().copied().find(|&at| at > 40.0);
			assert!(
				back_at.is_some_and(|at| at <= back_by),
				"stride {stride}: back to acquisition at {back_at:?}"
			);
			let acquired_at = run.acquired_at.expect("frequency never acquired");
			assert!(
				acquired_at > 40.0 && acquired_at < check_from,
				"stride {stride}: acquired at {acquired_at:.1} s"
			);
			assert!(!run.controller.acquiring_frequency());
			let integrator = run.controller.integrator_ppm();
			assert!(
				(integrator + 1_911.0).abs() <= 150.0,
				"stride {stride}: integrator {integrator:.0} ppm"
			);
			let (band, _) = steady_band(stride);
			let means = run.window_means(check_from, 5.0);
			assert!(means.iter().all(|m| band.contains(m)), "stride {stride}: {means:.3?}");
		}
	}

	#[test]
	fn the_sharp_edge_c1_plant_locks_without_false_slips() {
		// The real C1's 1↔2 edge is under a tenth of a frame wide. On it v2's
		// phase lock (P on the smoothed queue, kp 1600, ki 250) overshot the
		// edge onto the low plateau, unwound its integrator, bounced up to the
		// high one and back, and declared a cycle slip with no phase wrap; at
		// -1911 ppm its frequency acquisition (P on the smoothed queue) could
		// settle into slipping. Every case here locks with no slip and no
		// return to acquisition in steady state.
		let mut seed = 40;
		for (shape_name, shape, drifts) in [
			("sharp", SHARP_EDGE, &[1_911.0, -1_911.0][..]),
			("narrow", NARROW_EDGE, &[-1_911.0][..]),
		] {
			for &drift_ppm in drifts {
				for (reports, stride) in [("diagON", DIAG_ON), ("diagOFF", DIAG_OFF)] {
					for start_high in [true, false] {
						seed += 1;
						let case = format!(
							"{shape_name} {drift_ppm:+} ppm, {reports}, {}",
							if start_high { "startHi" } else { "startLo" }
						);
						let run = run_c1_shaped(shape, |_| drift_ppm, start_high, stride, seed, 90.0);
						let summary = check_lock(&run, drift_ppm, stride).unwrap_or_else(|why| panic!("{case}: {why}"));
						let slips = run.slips[89] - run.slips[30];
						assert_eq!(slips, 0, "{case}: {slips} slips in steady state");
						println!("{case}: {summary}");
					}
				}
			}
		}
	}

	#[test]
	fn the_c1_step_plant_holds_near_the_target_with_every_diagnostic() {
		// The queue's 5 s means from 30 s on stay near the target, not just
		// within the bounds: no standing offset from the 1↔2 step.
		let run = run_c1(|_| -1_911.0, false, DIAG_OFF, 3, 90.0);
		let means = run.window_means(30.0, 5.0);
		let mean = means.iter().sum::<f64>() / means.len() as f64;
		assert!((mean - 1.15).abs() < 0.05, "{mean:.3}: {means:.3?}");
	}

	#[test]
	fn the_c1_scene_cut_arrival_shift_is_not_a_cycle_slip() {
		// Live, after each scene cut (every 5 s here) the CBR frames shrink by
		// about a tenth for 0.5 to 1 s and arrive about 0.5 ms earlier, across
		// the C1's 0.3 to 0.6 ms edge: the queue visits 1.85 to 1.95 for that
		// long while its mean stays at 1.12 to 1.18. v2.1 took two such visits
		// in 12 s for a cycle slip. Here the arrival moves 0.08 frames towards
		// the high plateau for 0.75 or 1 s after each cut, the trim reaches the
		// display 12 vblanks late, and over 150 s the phase lock holds with no
		// slip and no return to frequency acquisition.
		let mut seed = 60;
		for drift_ppm in [1_911.0, -1_911.0] {
			for cut_shift_secs in [0.75, 1.0] {
				for start_high in [true, false] {
					seed += 1;
					let case = format!(
						"{drift_ppm:+} ppm, shift for {cut_shift_secs} s, {}",
						if start_high { "startHi" } else { "startLo" }
					);
					let path = C1Path {
						cut_shift: (0.08, cut_shift_secs),
						delay_vblanks: 12,
						..C1Path::DIRECT
					};
					let run = run_c1_with(SHARP_EDGE, path, |_| drift_ppm, start_high, DIAG_ON, seed, 150.0);
					let acquired_at = run
						.acquired_at
						.unwrap_or_else(|| panic!("{case}: frequency never acquired"));
					assert!(acquired_at < 50.0, "{case}: acquired at {acquired_at:.1} s");
					assert!(
						run.reacquired_at.iter().all(|&at| at < acquired_at && at < 45.0),
						"{case}: back to acquisition at {:?} (last acquired at {acquired_at:.1} s)",
						run.reacquired_at
					);
					let slips = run.slips[149] - run.slips[45];
					assert_eq!(slips, 0, "{case}: {slips} slips from 45 s");
					let integrator = run.controller.integrator_ppm();
					assert!(
						(integrator - drift_ppm).abs() <= 150.0,
						"{case}: integrator {integrator:.0} ppm"
					);
					let means = run.window_means(60.0, 5.0);
					let mean = means.iter().sum::<f64>() / means.len() as f64;
					assert!(
						(mean - 1.15).abs() < 0.05,
						"{case}: rq {mean:.3} on average: {means:.3?}"
					);
					assert!(means.iter().all(|m| (1.0..=1.35).contains(m)), "{case}: {means:.3?}");
					println!(
						"{case}: acquired at {acquired_at:.1} s, integrator {integrator:.0} ppm, rq {mean:.3} on average"
					);
				}
			}
		}
	}

	#[test]
	fn a_c1_scene_cut_late_frame_does_not_trap_acquisition_in_an_orbit() {
		// Live on -430 (-1911 ppm), each 5 s scene cut's first frame (230 to
		// 275 KB) arrived 4 to 7 ms, half a frame or more, late and slipped the
		// queue early whenever the phase was past the middle of its cycle. With
		// the integrator near -244 ppm the natural slip period is 5 s too: the
		// cuts injection-locked the slips, the queue spent ~2.5 s of each cut
		// high and ~2 s low, and the integrator orbited -200..-330 ppm for
		// 20 s and more without converging. Here every cut's first frame comes
		// 0.55 frames late and the frames after it 0.06 frames early for
		// 0.75 s, the trim reaches the display 12 vblanks late, and every case
		// acquires and then holds without a slip.
		let mut seed = 120;
		for (reports, stride) in [("diagON", DIAG_ON), ("diagOFF", DIAG_OFF)] {
			for cut_offset in [1.0, 2.0, 3.5] {
				for start_high in [true, false] {
					seed += 1;
					let case = format!(
						"{reports}, first cut at {cut_offset} s, {}",
						if start_high { "startHi" } else { "startLo" }
					);
					let path = C1Path {
						cut_shift: (0.06, 0.75),
						cut_spike: 0.55,
						cut_offset,
						delay_vblanks: 12,
					};
					let run = run_c1_with(SHARP_EDGE, path, |_| -1_911.0, start_high, stride, seed, 90.0);
					let acquired_at = run
						.acquired_at
						.unwrap_or_else(|| panic!("{case}: frequency never acquired"));
					assert!(
						!run.controller.acquiring_frequency(),
						"{case}: back in acquisition (last acquired at {acquired_at:.1} s)"
					);
					assert!(acquired_at < 65.0, "{case}: acquired at {acquired_at:.1} s");
					let integrator = run.controller.integrator_ppm();
					assert!(
						(integrator + 1_911.0).abs() <= 150.0,
						"{case}: integrator {integrator:.0} ppm"
					);
					let from = (acquired_at + 5.0).ceil() as usize;
					let slips = run.slips[89] - run.slips[from];
					assert_eq!(slips, 0, "{case}: {slips} slips from {from} s");
					println!("{case}: acquired at {acquired_at:.1} s, integrator {integrator:.0} ppm");
				}
			}
		}
	}

	#[test]
	fn a_c1_clock_jump_is_a_cycle_slip_in_either_direction() {
		// Locked, then the display's clock jumps: by 3822 ppm (+1911 to -1911
		// and back), slipping a cycle every 2.2 s with 0.65 s on the high
		// plateau, the fast slips; and by 1911 ppm (to 0), the sustained ones.
		// With the diagnostics on either is noticed within 25 s, and the
		// controller acquires the new frequency and locks on it.
		//
		// Except `+1911 → 0`, given 70 s: a host 1911 ppm too slow for the
		// display spends ~78 % of each cycle at `rq = 1` (mean ≈ 1.18), in the
		// same duty-cycle band as the 5 s scene cuts' visits to the high
		// plateau, so it waits for a window mean of 1.24 or more, or for the
		// integrator's bound, and then re-acquires cleanly.
		const JUMP_AT: f64 = 60.0;
		for (seed, (before, after, noticed_within)) in [
			(1_911.0, -1_911.0, 25.0),
			(-1_911.0, 1_911.0, 25.0),
			(1_911.0, 0.0, 70.0),
			(-1_911.0, 0.0, 25.0),
		]
		.into_iter()
		.enumerate()
		{
			let case = format!("{before:+} -> {after:+} ppm");
			let drift = |t: f64| if t < JUMP_AT { before } else { after };
			// Time after noticing to acquire, then 30 s of steady lock.
			let duration = JUMP_AT + noticed_within + 75.0;
			let steady_from = duration - 30.0;
			let last = duration as usize - 1;
			let run = run_c1(drift, true, DIAG_ON, 80 + seed as u64, duration);
			assert!(
				run.reacquired_at.iter().all(|&at| at >= JUMP_AT),
				"{case}: false slip before the jump: {:?}",
				run.reacquired_at
			);
			let back_at = run.reacquired_at.first().copied();
			assert!(
				back_at.is_some_and(|at| at <= JUMP_AT + noticed_within),
				"{case}: back to acquisition at {back_at:?}"
			);
			let acquired_at = run.acquired_at.expect("frequency never acquired");
			assert!(
				acquired_at > JUMP_AT && !run.controller.acquiring_frequency(),
				"{case}: last acquired at {acquired_at:.1} s"
			);
			let integrator = run.controller.integrator_ppm();
			assert!(
				(integrator - after).abs() <= 150.0,
				"{case}: integrator {integrator:.0} ppm"
			);
			let slips = run.slips[last] - run.slips[steady_from as usize];
			assert_eq!(slips, 0, "{case}: {slips} slips from {steady_from} s");
			let (band, _) = steady_band(DIAG_ON);
			let means = run.window_means(steady_from, 5.0);
			assert!(means.iter().all(|m| band.contains(m)), "{case}: {means:.3?}");
			println!(
				"{case}: back to acquisition at {:.1} s, acquired at {acquired_at:.1} s, integrator {integrator:.0} ppm",
				back_at.unwrap()
			);
		}
	}

	/// The lock over many seeds and drifts, on each step shape, for tuning:
	/// `cargo test --release c1_lock_sweep -- --ignored --nocapture`.
	///
	/// [`check_lock`] judges the steady state from 30 s on; with frequency
	/// acquisition taking 25–30 s (median) at ±1911 ppm, a run that acquires
	/// late is still settling then, so the sweep also counts the failures
	/// judged from 45 s on.
	#[test]
	#[ignore = "a tuning sweep, slow in debug builds"]
	fn c1_lock_sweep() {
		for (shape_name, shape, (reports, stride)) in [
			("soft", SOFT_EDGE, ("diagON", DIAG_ON)),
			("soft", SOFT_EDGE, ("diagOFF", DIAG_OFF)),
			("sharp", SHARP_EDGE, ("diagON", DIAG_ON)),
			("sharp", SHARP_EDGE, ("diagOFF", DIAG_OFF)),
			("narrow", NARROW_EDGE, ("diagON", DIAG_ON)),
			("narrow", NARROW_EDGE, ("diagOFF", DIAG_OFF)),
		] {
			for drift_ppm in [
				2_400.0, 1_911.0, 1_000.0, 300.0, -1.0, -300.0, -1_000.0, -1_911.0, -2_400.0,
			] {
				let (mut runs, mut failures, mut late, mut acquired, mut slips, mut back) =
					(0, Vec::new(), 0, Vec::new(), 0, 0);
				for seed in 100..200 {
					for start_high in [true, false] {
						runs += 1;
						let run = run_c1_shaped(shape, |_| drift_ppm, start_high, stride, seed, 90.0);
						acquired.push(run.acquired_at.unwrap_or(f64::INFINITY));
						slips += run.slips[89] - run.slips[30];
						back += run.reacquired_at.iter().filter(|&&at| at >= 30.0).count();
						if let Err(why) = check_lock(&run, drift_ppm, stride) {
							failures.push(format!("seed {seed} startHi={start_high}: {why}"));
						}
						late += usize::from(check_lock_from(&run, drift_ppm, stride, 45).is_err());
					}
				}
				acquired.sort_by(f64::total_cmp);
				println!(
					"{shape_name:6} {reports:7} {drift_ppm:+6} ppm: {}/{runs} failed ({late} judged from 45 s), frequency \
					 acquired by {:.1} s (median {:.1} s), {slips} slips and {back} returns to acquisition from 30 s",
					failures.len(),
					acquired[acquired.len() - 1],
					acquired[acquired.len() / 2],
				);
				for failure in failures.iter().take(3) {
					println!("    {failure}");
				}
			}
		}
	}
}
