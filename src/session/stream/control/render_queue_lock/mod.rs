//! Phase lock for a client that reports how many decoded frames wait for its display.
//!
//! [`super::phase_lock`] needs a client that times each frame against its display. A TV that hides
//! its display's timing, such as the LG C1, can only tell the depth of its render queue: the Aurora
//! fork for it reports that twice a second, as an input event ([`PhaseLockReport`]). The
//! [`PhaseLockController`] turns the reports into a trim of the compositor's frame interval, which
//! holds the queue at a steady depth.

mod controller;

use std::time::{Duration, Instant};

use ferriscope::FramePacing;

pub(crate) use controller::{PhaseLockController, PhaseLockParams, PhaseLockReport, is_phase_lock_report};

/// The lock of one session. Its methods give the compositor's new frame pacing when it changes.
pub(crate) struct RenderQueueLock {
	/// `None` when `stream.video.phase_lock` is off.
	params: Option<PhaseLockParams>,
	/// The controller, from the first report on, and the output's refresh rate in mHz that it is for.
	controller: Option<(u32, PhaseLockController)>,
	/// The trim the compositor has, in ppm.
	applied: i32,
	/// Whether a report came while the lock is off (logged once).
	ignored: bool,
}

impl RenderQueueLock {
	pub(crate) fn new(params: Option<PhaseLockParams>) -> Self {
		Self {
			params,
			controller: None,
			applied: 0,
			ignored: false,
		}
	}

	/// Take a report. `rate_millihz` is the output's refresh rate, and `frames_sent` counts the
	/// encoded frames sent so far. A report that this host cannot read is skipped.
	pub(crate) fn report(
		&mut self,
		event: &[u8],
		rate_millihz: u32,
		frames_sent: u64,
		now: Instant,
	) -> Option<FramePacing> {
		let Some(params) = self.params else {
			if !std::mem::replace(&mut self.ignored, true) {
				tracing::debug!("Ignoring render queue reports: stream.video.phase_lock is off.");
			}
			return None;
		};
		let report = match PhaseLockReport::parse(event) {
			Ok(report) => report,
			Err(e) => {
				tracing::debug!("Skipping a render queue report: {e}.");
				return None;
			},
		};
		self.follow_rate(rate_millihz);
		let (_, controller) = self.controller.get_or_insert_with(|| {
			tracing::info!(
				target_rq = params.target_rq,
				"The client reports its render queue: locking the frames to its display."
			);
			let fps = f64::from(rate_millihz) / 1000.0;
			(rate_millihz, PhaseLockController::new(params, fps))
		});
		let trim = controller.on_report(&report, frames_sent, now);
		self.apply(rate_millihz, trim)
	}

	/// Let the trim go when the reports stop.
	pub(crate) fn poll(&mut self, rate_millihz: u32, now: Instant) -> Option<FramePacing> {
		self.follow_rate(rate_millihz);
		let trim = self.controller.as_mut()?.1.tick(now);
		self.apply(rate_millihz, trim)
	}

	/// The client is gone: the compositor goes back to its own clock.
	pub(crate) fn reset(&mut self) -> Option<FramePacing> {
		self.controller = None;
		self.apply(0, 0)
	}

	/// A change of the refresh rate drops the compositor's pacing, and what was learned about the
	/// queue at the old rate says little about the new one.
	fn follow_rate(&mut self, rate_millihz: u32) {
		if self.controller.as_ref().is_some_and(|(rate, _)| *rate != rate_millihz) {
			self.controller = None;
			self.applied = 0;
		}
	}

	fn apply(&mut self, rate_millihz: u32, trim: i32) -> Option<FramePacing> {
		if std::mem::replace(&mut self.applied, trim) == trim {
			return None;
		}
		Some(pacing(rate_millihz, trim))
	}
}

/// The pacing that makes the interval of a rate longer by `trim` ppm.
fn pacing(rate_millihz: u32, trim: i32) -> FramePacing {
	let interval = (trim != 0 && rate_millihz != 0)
		.then(|| Duration::from_secs_f64(1000.0 / f64::from(rate_millihz) * (1.0 + f64::from(trim) / 1e6)));
	FramePacing { interval, shift_ns: 0 }
}

#[cfg(test)]
mod tests {
	use super::controller::HAS_RENDER_QUEUE;
	use super::*;

	const RATE: u32 = 120_000;

	/// A report of a full queue, two frames deep.
	fn deep() -> Vec<u8> {
		let report = PhaseLockReport {
			flags: HAS_RENDER_QUEUE,
			sample_count: 60,
			rq_avg_milli: 2000,
			rq_min_milli: 1000,
			rq_zero_permille: 0,
			vsync_phase_us: i32::MIN,
		};
		report.encode().to_vec()
	}

	/// Two reports a second for `seconds`; the last pacing they gave.
	fn run(lock: &mut RenderQueueLock, start: Instant, rate: u32, seconds: u32) -> (Option<FramePacing>, Instant) {
		let mut last = None;
		let mut now = start;
		for half in 0..seconds * 2 {
			now = start + Duration::from_millis(500) * half;
			let frames = u64::from(half) * u64::from(rate) / 2000;
			last = lock.report(&deep(), rate, frames, now).or(last);
		}
		(last, now)
	}

	#[test]
	fn the_trim_makes_the_interval_longer() {
		assert_eq!(pacing(RATE, 0), FramePacing::default());
		let slower = pacing(RATE, 1911).interval.unwrap().as_secs_f64();
		assert!((slower * 120.0 - 1.001911).abs() < 1e-6, "{slower}");
		let faster = pacing(119_880, -1911).interval.unwrap().as_secs_f64();
		assert!((faster * 119.88 - 0.998089).abs() < 1e-6, "{faster}");
	}

	#[test]
	fn a_deep_queue_slows_the_compositor_until_the_client_leaves() {
		let mut lock = RenderQueueLock::new(Some(PhaseLockParams::default()));
		let (pacing, _) = run(&mut lock, Instant::now(), RATE, 6);
		let interval = pacing.expect("a new pacing").interval.expect("a trimmed interval");
		assert!(interval > Duration::from_secs_f64(1.0 / 120.0), "{interval:?}");
		assert_eq!(lock.reset(), Some(FramePacing::default()));
		// It is back already.
		assert_eq!(lock.reset(), None);
	}

	#[test]
	fn the_trim_goes_when_the_reports_stop() {
		let mut lock = RenderQueueLock::new(Some(PhaseLockParams::default()));
		let (_, mut now) = run(&mut lock, Instant::now(), RATE, 6);
		let mut last = None;
		for _ in 0..1000 {
			now += Duration::from_millis(10);
			last = lock.poll(RATE, now).or(last);
		}
		assert_eq!(last, Some(FramePacing::default()));
	}

	#[test]
	fn a_new_refresh_rate_starts_over() {
		let mut lock = RenderQueueLock::new(Some(PhaseLockParams::default()));
		let (pacing, now) = run(&mut lock, Instant::now(), RATE, 6);
		assert!(pacing.is_some());
		// The compositor dropped the trim itself, and the controller warms up again.
		assert_eq!(lock.poll(60_000, now), None);
		assert_eq!(lock.applied, 0);
		assert_eq!(lock.report(&deep(), 60_000, 0, now), None);
	}

	#[test]
	fn without_the_setting_or_a_valid_report_nothing_changes() {
		let mut off = RenderQueueLock::new(None);
		assert_eq!(run(&mut off, Instant::now(), RATE, 6).0, None);
		let mut lock = RenderQueueLock::new(Some(PhaseLockParams::default()));
		assert_eq!(lock.report(&deep()[..12], RATE, 0, Instant::now()), None);
		assert!(lock.controller.is_none());
		assert_eq!(lock.poll(RATE, Instant::now()), None);
	}
}
