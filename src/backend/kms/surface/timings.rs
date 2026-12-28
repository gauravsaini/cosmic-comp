use std::{collections::VecDeque, num::NonZeroU64, time::Duration};

use smithay::{
    backend::drm::DrmNode,
    utils::{Clock, Monotonic, Time},
};
use tracing::{debug, error};

const BASE_SAFETY_MARGIN: Duration = Duration::from_millis(3);
const SAMPLE_TIME_WINDOW: usize = 5;
/// Hysteresis hold window (frames) before demoting back to double buffering (Mutter !1441).
const TRIPLE_BUFFER_HOLD_FRAMES: u32 = 45;

pub struct Timings {
    refresh_interval_ns: Option<NonZeroU64>,
    min_refresh_interval_ns: Option<NonZeroU64>,
    vrr: bool,
    vendor: Option<u32>,

    pub in_flight_frames: VecDeque<PendingFrame>,
    pub previous_frames: VecDeque<Frame>,
    triple_buffering_hold: u32,
}

#[derive(Debug)]
pub struct PendingFrame {
    render_start: Time<Monotonic>,
    render_duration_elements: Option<Duration>,
    render_duration_draw: Option<Duration>,
    presentation_submitted: Option<Time<Monotonic>>,
}

#[derive(Debug)]
pub struct Frame {
    pub render_start: Time<Monotonic>,
    pub render_duration_elements: Duration,
    pub render_duration_draw: Duration,
    pub presentation_submitted: Time<Monotonic>,
    pub presentation_presented: Time<Monotonic>,
}

impl Frame {
    fn render_time(&self) -> Duration {
        self.render_duration_elements + self.render_duration_draw
    }

    fn submit_time(&self) -> Duration {
        Time::elapsed(&self.render_start, self.presentation_submitted)
    }

    fn frame_time(&self) -> Duration {
        Time::elapsed(&self.render_start, self.presentation_presented)
    }
}

impl Timings {
    const CLEANUP: usize = 360;

    pub fn new(
        refresh_interval: Option<Duration>,
        min_interval: Option<Duration>,
        vrr: bool,
        node: DrmNode,
    ) -> Self {
        let refresh_interval_ns = if let Some(interval) = &refresh_interval {
            assert_eq!(interval.as_secs(), 0);
            Some(NonZeroU64::new(interval.subsec_nanos().into()).unwrap())
        } else {
            None
        };

        let min_refresh_interval_ns = if let Some(interval) = &min_interval {
            assert_eq!(interval.as_secs(), 0);
            Some(NonZeroU64::new(interval.subsec_nanos().into()).unwrap())
        } else {
            None
        };

        let vendor = if let Ok(vendor) = std::fs::read_to_string(format!(
            "/sys/class/drm/renderD{}/device/vendor",
            node.minor()
        )) {
            u32::from_str_radix(&vendor.trim()[2..], 16).ok()
        } else {
            None
        };

        Self {
            refresh_interval_ns,
            min_refresh_interval_ns,
            vrr,
            vendor,

            in_flight_frames: VecDeque::with_capacity(2),
            previous_frames: VecDeque::new(),
            triple_buffering_hold: 0,
        }
    }

    pub fn refresh_interval(&self) -> Duration {
        match self.refresh_interval_ns {
            Some(ns) => Duration::from_nanos(ns.get()),
            None => Duration::ZERO,
        }
    }

    pub fn set_refresh_interval(&mut self, interval: Option<Duration>) {
        self.refresh_interval_ns = interval
            .map(|duration| duration.subsec_nanos() as u64)
            .and_then(NonZeroU64::new);

        self.previous_frames.clear();
    }

    pub fn set_min_refresh_interval(&mut self, min_interval: Option<Duration>) {
        self.min_refresh_interval_ns = min_interval
            .map(|duration| duration.subsec_nanos() as u64)
            .and_then(NonZeroU64::new);
    }

    pub fn set_vrr(&mut self, vrr: bool) {
        self.vrr = vrr;
    }

    pub fn vrr(&self) -> bool {
        self.vrr
    }

    pub fn is_triple_buffering_active(&self) -> bool {
        !self.vrr && self.triple_buffering_hold > 0
    }

    pub fn promote_triple_buffering(&mut self) {
        if !self.vrr {
            let was_active = self.triple_buffering_hold > 0;
            self.triple_buffering_hold = TRIPLE_BUFFER_HOLD_FRAMES;
            if let Some(m) = crate::logger::kms_metrics() {
                if !was_active {
                    m.triple_promotions_total.inc();
                }
                m.triple_buffered.set(1);
            }
        }
    }

    pub fn start_render(&mut self, clock: &Clock<Monotonic>) {
        // Drop any aborted unsubmitted render attempt before pushing a fresh frame.
        if self
            .in_flight_frames
            .back()
            .is_some_and(|f| f.presentation_submitted.is_none())
        {
            let _ = self.in_flight_frames.pop_back();
        }
        while self.in_flight_frames.len() >= 2 {
            let _ = self.in_flight_frames.pop_front();
        }
        self.in_flight_frames.push_back(PendingFrame {
            render_start: clock.now(),
            render_duration_elements: None,
            render_duration_draw: None,
            presentation_submitted: None,
        });
    }

    pub fn elements_done(&mut self, clock: &Clock<Monotonic>) {
        if let Some(frame) = self.in_flight_frames.back_mut() {
            frame.render_duration_elements = Some(Time::elapsed(&frame.render_start, clock.now()));
        }
    }

    pub fn draw_done(&mut self, clock: &Clock<Monotonic>) {
        if let Some(frame) = self.in_flight_frames.back_mut() {
            frame.render_duration_draw = Some(
                Time::elapsed(&frame.render_start, clock.now())
                    .saturating_sub(frame.render_duration_elements.unwrap_or(Duration::ZERO)),
            );
        }
    }

    pub fn submitted_for_presentation(&mut self, clock: &Clock<Monotonic>) {
        let now = clock.now();
        let mut should_promote = false;
        if let Some(frame) = self.in_flight_frames.back_mut() {
            frame.presentation_submitted = Some(now);
            if let Some(refresh_ns) = self.refresh_interval_ns {
                let submit_dur = Time::elapsed(&frame.render_start, now);
                let budget = Duration::from_nanos(refresh_ns.get() * 3 / 4);
                if submit_dur + BASE_SAFETY_MARGIN >= budget {
                    should_promote = true;
                }
            }
        }
        if should_promote {
            self.promote_triple_buffering();
        }
    }

    pub fn presented(&mut self, value: Time<Monotonic>) {
        let submitted_pos = self
            .in_flight_frames
            .iter()
            .position(|f| f.presentation_submitted.is_some());
        if let Some(idx) = submitted_pos
            && let Some(frame) = self.in_flight_frames.remove(idx)
        {
            let prev_presented = self.previous_frames.back().map(|f| f.presentation_presented);
            let new_frame = Frame {
                render_start: frame.render_start,
                render_duration_elements: frame.render_duration_elements.unwrap_or_default(),
                render_duration_draw: frame.render_duration_draw.unwrap_or_default(),
                presentation_submitted: frame.presentation_submitted.unwrap(),
                presentation_presented: value,
            };
            if new_frame.render_start > new_frame.presentation_submitted {
                debug!(
                    "frame time overflowed: {}",
                    new_frame.frame_time().as_millis()
                );
            }

            if let Some(refresh_ns) = self.refresh_interval_ns {
                let refresh = Duration::from_nanos(refresh_ns.get());
                let missed_vblank = prev_presented.is_some_and(|prev| {
                    Time::elapsed(&prev, value) > (refresh + refresh / 2)
                        && Time::elapsed(&new_frame.render_start, value) > refresh
                });
                if missed_vblank
                    && let Some(m) = crate::logger::kms_metrics()
                {
                    m.missed_vblanks_total.inc();
                }
                if missed_vblank || new_frame.submit_time() + BASE_SAFETY_MARGIN >= (refresh * 3 / 4) {
                    self.promote_triple_buffering();
                } else if new_frame.submit_time() + BASE_SAFETY_MARGIN <= (refresh * 3 / 5) {
                    self.triple_buffering_hold = self.triple_buffering_hold.saturating_sub(1);
                }
            }

            if let Some(m) = crate::logger::kms_metrics() {
                m.frames_presented_total.inc();
                m.render_elements_us
                    .observe(new_frame.render_duration_elements.as_micros().min(u128::from(u64::MAX)) as u64);
                m.render_draw_us
                    .observe(new_frame.render_duration_draw.as_micros().min(u128::from(u64::MAX)) as u64);
                m.submit_us
                    .observe(new_frame.submit_time().as_micros().min(u128::from(u64::MAX)) as u64);
                m.present_us
                    .observe(new_frame.frame_time().as_micros().min(u128::from(u64::MAX)) as u64);
                m.triple_buffered
                    .set(i64::from(self.is_triple_buffering_active()));
            }

            self.previous_frames.push_back(new_frame);

            if let Some(overflow) = self.previous_frames.len().checked_sub(Self::CLEANUP * 2) {
                self.previous_frames = self.previous_frames.split_off(overflow + Self::CLEANUP);
            }
        }
    }

    pub fn discard_current_frame(&mut self) {
        self.in_flight_frames.clear();
    }

    pub fn discard_unsubmitted_frame(&mut self) {
        if self
            .in_flight_frames
            .back()
            .is_some_and(|f| f.presentation_submitted.is_none())
        {
            let _ = self.in_flight_frames.pop_back();
        }
    }

    /// Computes delay before starting a triple-buffered render-ahead frame (Mutter MR !1441).
    pub fn next_triple_render_time(&self, clock: &Clock<Monotonic>) -> Duration {
        let Some(refresh_ns) = self.refresh_interval_ns else {
            return Duration::ZERO;
        };
        if self.vendor == Some(0x10de) {
            return Duration::ZERO;
        }
        let refresh = Duration::from_nanos(refresh_ns.get());
        let Some(avg_submittime) = self.avg_submittime(SAMPLE_TIME_WINDOW) else {
            return Duration::ZERO;
        };
        // When CPU + GPU work approaches or exceeds one refresh period, overlap immediately.
        if avg_submittime + BASE_SAFETY_MARGIN >= (refresh * 3 / 4) {
            return Duration::ZERO;
        }
        let target_vblank_2 = self.next_presentation_time(clock) + refresh;
        target_vblank_2.saturating_sub(avg_submittime + BASE_SAFETY_MARGIN)
    }

    pub fn max_rendertime(&self) -> Duration {
        self.previous_frames
            .iter()
            .map(|f| f.render_time())
            .max()
            .unwrap_or(Duration::ZERO)
    }

    pub fn min_rendertime(&self) -> Duration {
        self.previous_frames
            .iter()
            .map(|f| f.render_time())
            .min()
            .unwrap_or(Duration::ZERO)
    }

    pub fn max_frametime(&self, window: usize) -> Duration {
        self.previous_frames
            .iter()
            .rev()
            .take(window)
            .map(|f| f.frame_time())
            .max()
            .unwrap_or(Duration::ZERO)
    }

    pub fn min_frametime(&self, window: usize) -> Duration {
        self.previous_frames
            .iter()
            .rev()
            .take(window)
            .map(|f| f.frame_time())
            .min()
            .unwrap_or(Duration::ZERO)
    }

    pub fn avg_rendertime(&self) -> Duration {
        let Some(sum_rendertime) = self
            .previous_frames
            .iter()
            .map(|f| f.render_time())
            .try_fold(Duration::ZERO, |acc, x| acc.checked_add(x))
        else {
            return Duration::ZERO;
        };

        sum_rendertime
            .checked_div(self.previous_frames.len() as u32)
            .unwrap_or(Duration::ZERO)
    }

    pub fn avg_submittime(&self, window: usize) -> Option<Duration> {
        if self.previous_frames.len() < window || window == 0 {
            return None;
        }

        Some(
            self.previous_frames
                .iter()
                .rev()
                .take(window)
                .map(|f| f.submit_time())
                .try_fold(Duration::ZERO, |acc, x| acc.checked_add(x))?
                / (window.min(self.previous_frames.len()) as u32),
        )
    }

    pub fn avg_frametime(&self, window: usize) -> Option<Duration> {
        if self.previous_frames.len() < window || window == 0 {
            return None;
        }

        Some(
            self.previous_frames
                .iter()
                .rev()
                .take(window)
                .map(|f| f.frame_time())
                .try_fold(Duration::ZERO, |acc, x| acc.checked_add(x))?
                / (window.min(self.previous_frames.len()) as u32),
        )
    }

    pub fn avg_fps(&self) -> f64 {
        if self.previous_frames.is_empty() {
            return 0.0;
        }
        let secs = match (self.previous_frames.front(), self.previous_frames.back()) {
            (Some(Frame { render_start, .. }), Some(end_frame)) => {
                Time::elapsed(render_start, end_frame.render_start) + end_frame.frame_time()
            }
            _ => {
                return 0.0;
            }
        }
        .as_secs_f64();

        1.0 / (secs / self.previous_frames.len() as f64)
    }

    pub fn next_presentation_time(&self, clock: &Clock<Monotonic>) -> Duration {
        let real_now: Duration = clock.now().into();
        let mut now = real_now;

        let Some(refresh_interval_ns) = self.refresh_interval_ns else {
            return Duration::ZERO;
        };
        let Some(last_presentation_time): Option<Duration> = self
            .previous_frames
            .back()
            .map(|frame| frame.presentation_presented.into())
        else {
            return Duration::ZERO;
        };
        let refresh_interval_ns = refresh_interval_ns.get();

        if now <= last_presentation_time {
            // Got an early VBlank.
            let orig_now = now;
            now += Duration::from_nanos(refresh_interval_ns);

            if now < last_presentation_time {
                // Not sure when this can happen.
                error!(
                    now = ?orig_now,
                    ?last_presentation_time,
                    "got a 2+ early VBlank, {:?} until presentation",
                    last_presentation_time - now,
                );
                now = last_presentation_time + Duration::from_nanos(refresh_interval_ns);
            }
        }

        let since_last = now - last_presentation_time;
        let since_last_ns =
            since_last.as_secs() * 1_000_000_000 + u64::from(since_last.subsec_nanos());
        let to_next_ns = (since_last_ns / refresh_interval_ns + 1) * refresh_interval_ns;

        // If VRR is enabled and more than one frame passed since last presentation, assume that we
        // can present immediately.
        if self.vrr && to_next_ns > refresh_interval_ns {
            Duration::ZERO
        } else {
            (last_presentation_time + Duration::from_nanos(to_next_ns)).saturating_sub(real_now)
        }
    }

    pub fn past_min_render_time(&self, clock: &Clock<Monotonic>) -> bool {
        let now: Duration = clock.now().into();
        let Some(min_refresh_interval_ns) = self.min_refresh_interval_ns else {
            return true;
        };
        let Some(last_presentation_time): Option<Duration> = self
            .previous_frames
            .back()
            .map(|frame| frame.presentation_presented.into())
        else {
            return true;
        };

        let min_refresh_interval_ns = min_refresh_interval_ns.get();
        if now <= last_presentation_time {
            return false;
        }

        const MIN_MARGIN: Duration = Duration::from_millis(3);
        let baseline = if let Some(refresh_interval_ns) = self.refresh_interval_ns {
            MIN_MARGIN.max(Duration::from_nanos(refresh_interval_ns.get() / 2))
        } else {
            MIN_MARGIN
        };

        let next_presentation_time =
            last_presentation_time + Duration::from_nanos(min_refresh_interval_ns);
        let deadline = next_presentation_time.saturating_sub(
            if let Some(avg_submittime) = self.avg_submittime(SAMPLE_TIME_WINDOW) {
                avg_submittime
            } else {
                baseline
            } + BASE_SAFETY_MARGIN,
        );

        now >= deadline
    }

    pub fn next_render_time(&self, clock: &Clock<Monotonic>) -> Duration {
        let Some(refresh_interval) = self.refresh_interval_ns else {
            return Duration::ZERO; // we don't know what to expect, so render immediately.
        };

        const MIN_MARGIN: Duration = Duration::from_millis(3);
        let baseline = MIN_MARGIN.max(Duration::from_nanos(refresh_interval.get() / 2));

        let estimated_presentation_time = self.next_presentation_time(clock);
        if estimated_presentation_time.is_zero() {
            return Duration::ZERO;
        }

        // HACK: Nvidia returns `page_flip`/`commit` early, so we have no information to optimize latency on submission.
        if self.vendor == Some(0x10de) {
            return Duration::ZERO;
        }

        let Some(avg_submittime) = self.avg_submittime(SAMPLE_TIME_WINDOW) else {
            return estimated_presentation_time.saturating_sub(baseline + BASE_SAFETY_MARGIN);
        };

        let margin = avg_submittime + BASE_SAFETY_MARGIN;
        estimated_presentation_time.saturating_sub(margin)
    }
}
