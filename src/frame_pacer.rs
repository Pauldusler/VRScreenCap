//! Decides which captured frame each headset frame shows.
//!
//! The game and the headset run on independent clocks, even at the same nominal
//! rate. Sampling "whatever is there" makes jitter decide between repeating and
//! skipping whenever the two are nearly in phase. A small queue with a dead band
//! turns that into one clean repeat or skip per drift period.

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU32, AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};

/// Hard limit while nobody consumes frames (headset idle).
const MAX_DEPTH: usize = 8;
const STATS_INTERVAL: Duration = Duration::from_secs(10);
/// Longer gaps are pauses (loading, menu), not pacing.
const PAUSE_GAP: Duration = Duration::from_millis(250);
/// What is drawn within this time after a copy was requested still gets into it.
const COPY_START: Duration = Duration::from_micros(1500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacingMode {
    /// Smooth out jitter through the queue. With `limit` frames waiting, the oldest
    /// is skipped; fluctuations of up to `limit - 2` frames cost nothing.
    Buffered { limit: usize },
    /// Newest frame wins; mirrors what sampling the shared texture directly does.
    Latest,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PacerCounters {
    pub ticks: u64,
    pub repeated: u64,
    pub skipped: u64,
    pub depth_sum: u64,
}

pub struct FramePacer<T> {
    mode: PacingMode,
    queue: VecDeque<T>,
    current: Option<T>,
    counters: PacerCounters,
}

impl<T> FramePacer<T> {
    pub fn new(mode: PacingMode) -> Self {
        Self {
            mode,
            queue: VecDeque::with_capacity(MAX_DEPTH + 1),
            current: None,
            counters: PacerCounters::default(),
        }
    }

    pub fn push(&mut self, frame: T) {
        self.queue.push_back(frame);
        if self.queue.len() > MAX_DEPTH {
            self.skip_oldest();
        }
    }

    /// Gives up the oldest waiting frame. Returns false if none is waiting.
    pub fn skip_oldest(&mut self) -> bool {
        let skipped = self.queue.pop_front().is_some();
        self.counters.skipped += u64::from(skipped);
        skipped
    }

    /// Advances by one headset frame and returns the frame to show.
    pub fn tick(&mut self) -> Option<&T> {
        let depth = self.queue.len();
        if self.current.is_some() {
            self.counters.ticks += 1;
            self.counters.depth_sum += depth as u64;
            self.counters.repeated += u64::from(depth == 0);
        }

        let keep = match self.mode {
            // Frames piled up while nobody consumed them. One stays queued after showing
            // one, so it does not run empty right away. If that is not enough, every
            // repeat adds one.
            PacingMode::Buffered { limit } if depth > limit => 2,
            PacingMode::Buffered { limit } if depth == limit => limit - 1,
            PacingMode::Buffered { .. } => depth,
            PacingMode::Latest => 1,
        };
        while self.queue.len() > keep {
            self.skip_oldest();
        }

        if let Some(frame) = self.queue.pop_front() {
            self.current = Some(frame);
        }
        self.current.as_ref()
    }

    pub fn clear(&mut self) {
        self.queue.clear();
        self.current = None;
    }
}

/// Holds the render loop back if the runtime does not. SteamVR stops doing so while nobody
/// wears the headset, and hundreds of frames per second would take the GPU away from the
/// game.
#[derive(Default)]
pub struct Brake {
    due: Option<Instant>,
}

impl Brake {
    /// Frames that may come early, for example to catch up after a delay.
    const EARLY: u32 = 4;

    /// Call once per headset frame. Returns how long to wait before the next one.
    pub fn delay(&mut self, now: Instant, period: Duration) -> Duration {
        // A little faster than the headset, so that the runtime sets the pace if it can.
        let due = self.due.map_or(now, |due| due.max(now)) + period * 9 / 10;
        self.due = Some(due);
        due.saturating_duration_since(now + period * Self::EARLY)
    }
}

/// Thins out sources that publish a whole multiple of the headset rate, so the
/// queue sees one frame per headset frame.
#[derive(Default)]
pub struct Decimator {
    window_start: Option<Instant>,
    last: Option<Instant>,
    intervals: u32,
    divisor: u32,
    phase: u32,
}

impl Decimator {
    const WINDOW: Duration = Duration::from_secs(1);

    pub fn accept(&mut self, now: Instant, headset_period: Duration) -> bool {
        let paused = self
            .last
            .map_or(true, |last| now.duration_since(last) > PAUSE_GAP);
        self.last = Some(now);
        if paused {
            self.window_start = Some(now);
            self.intervals = 0;
        } else {
            self.intervals += 1;
        }

        if let Some(start) = self.window_start {
            let elapsed = now.duration_since(start);
            if elapsed >= Self::WINDOW && !headset_period.is_zero() {
                let per_headset_frame = headset_period.as_secs_f64() * f64::from(self.intervals)
                    / elapsed.as_secs_f64();
                // Round down: 120 fps on 72 Hz must not become 60 fps.
                self.divisor = (per_headset_frame + 0.05).floor() as u32;
                self.window_start = Some(now);
                self.intervals = 0;
            }
        }

        self.phase += 1;
        if self.phase >= self.divisor.max(1) {
            self.phase = 0;
            return true;
        }
        false
    }
}

/// Mean, deviation and maximum of a series of durations.
#[derive(Default)]
struct DurationStats {
    count: u32,
    sum: f64,
    sum_squares: f64,
    max: f64,
}

impl DurationStats {
    fn add(&mut self, duration: Duration) {
        if duration <= PAUSE_GAP {
            let ms = duration.as_secs_f64() * 1000.0;
            self.count += 1;
            self.sum += ms;
            self.sum_squares += ms * ms;
            self.max = self.max.max(ms);
        }
    }

    fn take_summary(&mut self) -> String {
        let stats = std::mem::take(self);
        if stats.count == 0 {
            return "none".into();
        }
        let mean = stats.sum / f64::from(stats.count);
        let variance = (stats.sum_squares / f64::from(stats.count) - mean * mean).max(0.0);
        format!(
            "{:.3} ms (sd {:.2}, max {:.1})",
            mean,
            variance.sqrt(),
            stats.max
        )
    }
}

/// The same for the time between events.
#[derive(Default)]
struct IntervalStats {
    last: Option<Instant>,
    gaps: DurationStats,
}

impl IntervalStats {
    fn mark(&mut self, now: Instant) {
        if let Some(last) = self.last.replace(now) {
            self.gaps.add(now.duration_since(last));
        }
    }
}

/// How far the GPU is behind the game, and what that would do to copies made as soon as
/// a frame is submitted.
#[derive(Default)]
struct DrawingStats {
    /// Frames that are not known to be drawn yet.
    pending: VecDeque<Instant>,
    last_submitted: Option<Instant>,
    last_time: Duration,
    times: DurationStats,
    drawn: u64,
    /// The frames such copies would have got the last two times.
    copied: Option<(u64, u64)>,
    uneven: u32,
}

impl DrawingStats {
    fn submitted(&mut self, now: Instant) {
        let (before, last) = self.copied.unwrap_or((self.drawn, self.drawn));
        self.uneven += u32::from(self.copied.is_some() && last != before + 1);
        self.copied = Some((last, self.drawn));
        self.last_submitted = Some(now);
        self.pending.push_back(now);
        if self.pending.len() > MAX_DEPTH {
            self.pending.pop_front();
        }
    }

    fn drawn(&mut self, now: Instant) {
        self.drawn += 1;
        if let (Some((_, copied)), Some(submitted)) = (&mut self.copied, self.last_submitted) {
            if now.duration_since(submitted) < COPY_START {
                *copied = self.drawn;
            }
        }
        // More than one is pending if the GPU is a whole frame behind, but also if a
        // signal got lost. The GPU does not fall behind that much all of a sudden.
        let nearest = (self.pending.iter())
            .map(|&submitted| now.duration_since(submitted))
            .enumerate()
            .min_by_key(|(_, time)| time.abs_diff(self.last_time));
        if let Some((index, time)) = nearest {
            self.pending.drain(..=index);
            self.last_time = time;
            self.times.add(time);
        }
    }

    fn take_summary(&mut self) -> String {
        format!(
            "{}, uneven without waiting for it {}",
            self.times.take_summary(),
            std::mem::take(&mut self.uneven)
        )
    }
}

/// Exclusive use of one capture slot; the slot is free again once every clone of
/// the surrounding `Arc` is gone.
pub struct SlotLease {
    index: usize,
    free: Arc<Mutex<Vec<usize>>>,
}

impl SlotLease {
    pub fn index(&self) -> usize {
        self.index
    }
}

impl Drop for SlotLease {
    fn drop(&mut self) {
        lock(&self.free).push(self.index);
    }
}

pub struct SlotPool {
    free: Arc<Mutex<Vec<usize>>>,
}

impl SlotPool {
    pub fn new(size: usize) -> Self {
        Self {
            free: Arc::new(Mutex::new((0..size).collect())),
        }
    }

    pub fn acquire(&self) -> Option<Arc<SlotLease>> {
        let index = lock(&self.free).pop()?;
        Some(Arc::new(SlotLease {
            index,
            free: self.free.clone(),
        }))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Nothing guarded here can be left half-updated by a panic.
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

/// A published frame: its slot, or `None` when frames are only being counted.
type FeedFrame = Option<Arc<SlotLease>>;

struct FeedState {
    pacer: FramePacer<FeedFrame>,
    source: IntervalStats,
    headset: IntervalStats,
    drawing: DrawingStats,
    copying: DurationStats,
    last_display_time_ns: Option<i64>,
    missed: u64,
    unfinished: u64,
    last_report: Instant,
}

/// Connects the capture thread to the render loop.
pub struct FrameFeed {
    state: Mutex<FeedState>,
    headset_period_ns: AtomicU64,
    /// Headset frames the GPU is still working on.
    rendering: AtomicU32,
    report: bool,
}

impl FrameFeed {
    pub fn new(mode: PacingMode, report: bool) -> Self {
        Self {
            state: Mutex::new(FeedState {
                pacer: FramePacer::new(mode),
                source: IntervalStats::default(),
                headset: IntervalStats::default(),
                drawing: DrawingStats::default(),
                copying: DurationStats::default(),
                last_display_time_ns: None,
                missed: 0,
                unfinished: 0,
                last_report: Instant::now(),
            }),
            headset_period_ns: AtomicU64::new(0),
            rendering: AtomicU32::new(0),
            report,
        }
    }

    pub fn headset_period(&self) -> Duration {
        Duration::from_nanos(self.headset_period_ns.load(Ordering::Relaxed))
    }

    /// Records that the game published a frame, captured or not.
    pub fn mark_source(&self, now: Instant) {
        lock(&self.state).source.mark(now);
    }

    /// Records that the game submitted a frame. Only useful together with `mark_drawn`.
    pub fn mark_submitted(&self, now: Instant) {
        lock(&self.state).drawing.submitted(now);
    }

    /// Records that the GPU has drawn a frame.
    pub fn mark_drawn(&self, now: Instant) {
        lock(&self.state).drawing.drawn(now);
    }

    /// Records how long a copy took.
    pub fn mark_copied(&self, time: Duration) {
        lock(&self.state).copying.add(time);
    }

    /// Records that a headset frame was handed to the GPU. `mark_rendered` has to
    /// follow when it is done.
    pub fn mark_rendering(&self) {
        self.rendering.fetch_add(1, Ordering::Relaxed);
    }

    pub fn mark_rendered(&self) {
        self.rendering.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn push(&self, frame: FeedFrame) {
        lock(&self.state).pacer.push(frame);
    }

    pub fn skip_oldest(&self) -> bool {
        lock(&self.state).pacer.skip_oldest()
    }

    pub fn clear(&self) {
        lock(&self.state).pacer.clear();
    }

    /// Call once per headset frame. Returns the slot to show, or `None` while the
    /// shared texture itself has to be shown.
    pub fn tick(&self, display_time_ns: i64, period_ns: i64) -> FeedFrame {
        self.headset_period_ns
            .store(period_ns.max(0) as u64, Ordering::Relaxed);
        let now = Instant::now();
        let mut state = lock(&self.state);
        state.headset.mark(now);
        if let Some(last) = state.last_display_time_ns.replace(display_time_ns) {
            if period_ns > 0 {
                let periods = (display_time_ns - last + period_ns / 2) / period_ns;
                state.missed += (periods - 1).max(0) as u64;
            }
        }
        // A whole frame later, it is too late for the headset to show it on time.
        state.unfinished += u64::from(self.rendering.load(Ordering::Relaxed) > 0);
        let frame = state.pacer.tick().cloned().flatten();

        let elapsed = now.duration_since(state.last_report);
        if self.report && elapsed >= STATS_INTERVAL {
            let counters = std::mem::take(&mut state.pacer.counters);
            let missed = std::mem::take(&mut state.missed);
            let unfinished = std::mem::take(&mut state.unfinished);
            let source = state.source.gaps.take_summary();
            let headset = state.headset.gaps.take_summary();
            let drawing = state.drawing.take_summary();
            let copying = state.copying.take_summary();
            let mode = state.pacer.mode;
            state.last_report = now;
            drop(state);
            log::info!(
                "Pacing {:?}, {:.1} s: game {}, headset {}, repeated {}, skipped {}, average queue {:.2}, missed headset frames {}, unfinished headset frames {}, copied in {}, drawn after submit {}",
                mode,
                elapsed.as_secs_f64(),
                source,
                headset,
                counters.repeated,
                counters.skipped,
                counters.depth_sum as f64 / counters.ticks.max(1) as f64,
                missed,
                unfinished,
                copying,
                drawing,
            );
        }
        frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brake_only_stops_a_loop_that_runs_away() {
        let period = Duration::from_micros(13_889);
        let mut brake = Brake::default();
        let mut now = Instant::now();
        // Paced by the runtime, with late frames and others that catch up.
        for frame in 0..1000 {
            assert_eq!(brake.delay(now, period), Duration::ZERO);
            now += match frame % 100 {
                50 => period * 4,
                51..=53 => Duration::from_millis(1),
                _ => period,
            };
        }
        // Not paced any more.
        let start = now;
        for _ in 0..1000 {
            now += brake.delay(now, period) + Duration::from_millis(1);
        }
        let rate = 1000.0 / (now - start).as_secs_f64();
        assert!((72.0..85.0).contains(&rate), "{rate} fps");
        // Paced again: no more waiting on top of the runtime.
        for _ in 0..1000 {
            now += period;
            assert_eq!(brake.delay(now, period), Duration::ZERO);
        }
        // The rate of the headset is not known yet.
        assert_eq!(Brake::default().delay(now, Duration::ZERO), Duration::ZERO);
    }

    const MS: f64 = 1e-3;
    const BUFFERED: PacingMode = PacingMode::Buffered { limit: 3 };

    /// Cheap deterministic noise in -1..1.
    struct Noise(u64);
    impl Noise {
        fn next(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % 20_001) as f64 / 10_000.0 - 1.0
        }
    }

    /// Runs both clocks and returns, per headset frame, how far the shown source
    /// frame moved on (1 = smooth, 0 = repeat, 2 = skip).
    fn simulate(
        mode: PacingMode,
        source_hz: f64,
        headset_hz: f64,
        jitter_s: f64,
        seconds: f64,
    ) -> Vec<i64> {
        simulate_delayed(mode, source_hz, headset_hz, jitter_s, seconds, |_| 0.0)
    }

    /// The same, with `delay` giving the lateness of single source frames.
    fn simulate_delayed(
        mode: PacingMode,
        source_hz: f64,
        headset_hz: f64,
        jitter_s: f64,
        seconds: f64,
        delay: impl Fn(i64) -> f64,
    ) -> Vec<i64> {
        let mut noise = Noise(0x9E37_79B9_7F4A_7C15);
        let mut pacer = FramePacer::new(mode);
        let mut decimator = Decimator::default();
        let origin = Instant::now();
        let period = Duration::from_secs_f64(1.0 / headset_hz);
        let mut arrival = |n: i64| 0.1 + n as f64 / source_hz + noise.next() * jitter_s + delay(n);
        let (mut n, mut next_arrival) = (0i64, arrival(0));
        let mut shown = None;
        let mut steps = Vec::new();
        for tick in 0..(seconds * headset_hz) as i64 {
            let now = tick as f64 / headset_hz;
            while next_arrival <= now {
                if decimator.accept(origin + Duration::from_secs_f64(next_arrival), period) {
                    pacer.push(n);
                }
                n += 1;
                next_arrival = arrival(n);
            }
            if let Some(&frame) = pacer.tick() {
                if let Some(previous) = shown.replace(frame) {
                    steps.push(frame - previous);
                }
            }
        }
        steps
    }

    fn uneven(steps: &[i64], expected: i64) -> Vec<usize> {
        (0..steps.len()).filter(|&i| steps[i] != expected).collect()
    }

    #[test]
    fn drift_costs_one_clean_slip_per_period() {
        // The larger jitter is that of a signal that waits for the GPU.
        for (source_hz, jitter, limit) in [
            (72.02, 3.0, 3),
            (71.98, 3.0, 3),
            (72.02, 6.0, 4),
            (71.98, 6.0, 4),
        ] {
            // 0.02 Hz apart: the phase wraps every 50 s, 12 times in 10 minutes.
            let mode = PacingMode::Buffered { limit };
            let buffered = simulate(mode, source_hz, 72.0, jitter * MS, 600.0);
            let slips = uneven(&buffered[720..], 1);
            assert!(
                slips.len() <= 13,
                "{source_hz}, {jitter} ms: {} slips",
                slips.len()
            );
            assert!(
                slips.windows(2).all(|pair| pair[1] - pair[0] > 72 * 20),
                "{source_hz}, {jitter} ms: slips cluster at {slips:?}"
            );

            // The behaviour being fixed: the same clocks without the queue.
            let latest = simulate(PacingMode::Latest, source_hz, 72.0, jitter * MS, 600.0);
            assert!(uneven(&latest[720..], 1).len() > 20 * slips.len().max(1));
        }
    }

    #[test]
    fn equal_clocks_never_slip_after_settling() {
        for (jitter, limit) in [(3.0, 3), (6.0, 4)] {
            let mode = PacingMode::Buffered { limit };
            let steps = simulate(mode, 72.0, 72.0, jitter * MS, 300.0);
            assert!(uneven(&steps[720..], 1).is_empty(), "{jitter} ms");
        }
    }

    #[test]
    fn late_frames_cost_nothing_once_one_more_may_wait() {
        // The statistics of a game look as if one came this late every five seconds.
        let late = |n: i64| if n % 360 == 0 { 20.0 * MS } else { 0.0 };
        let uneven_with = |limit| {
            // Where in the headset frame the game's frames come decides how much it takes.
            let phases = (0..14).map(|phase| {
                let steps = simulate_delayed(
                    PacingMode::Buffered { limit },
                    72.0,
                    72.0,
                    1.0 * MS,
                    120.0,
                    |n| late(n) + f64::from(phase) * MS,
                );
                // Starts between two of the late frames.
                uneven(&steps[1620..], 1).len()
            });
            phases.max()
        };
        // A repeat and a skip for each of the 19 left.
        assert_eq!(uneven_with(3), Some(2 * 19));
        assert_eq!(uneven_with(4), Some(0));
    }

    #[test]
    fn double_rate_source_advances_evenly() {
        let steps = simulate(BUFFERED, 144.0, 72.0, 1.0 * MS, 120.0);
        assert!(uneven(&steps[720..], 2).is_empty());
    }

    #[test]
    fn half_rate_source_never_skips_and_alternates() {
        let steps = simulate(BUFFERED, 36.0, 72.0, 0.0, 60.0);
        assert!(steps[72..].windows(2).all(|pair| pair[0] + pair[1] == 1));
    }

    #[test]
    fn faster_non_multiple_source_is_not_decimated() {
        let steps = simulate(BUFFERED, 120.0, 72.0, 1.0 * MS, 60.0);
        assert!(steps[720..].iter().all(|&step| step >= 1));
    }

    #[test]
    fn pause_repeats_last_frame_and_resumes() {
        let mut pacer = FramePacer::new(BUFFERED);
        assert_eq!(pacer.tick(), None);
        pacer.push(1);
        assert_eq!(pacer.tick(), Some(&1));
        for _ in 0..1000 {
            assert_eq!(pacer.tick(), Some(&1));
        }
        pacer.push(2);
        assert_eq!(pacer.tick(), Some(&2));
        pacer.clear();
        assert_eq!(pacer.tick(), None);
    }

    #[test]
    fn queue_is_bounded_while_headset_is_idle() {
        let mut pacer = FramePacer::new(BUFFERED);
        (0..1000).for_each(|n| pacer.push(n));
        assert_eq!(pacer.queue.len(), MAX_DEPTH);
        assert_eq!(pacer.tick(), Some(&998));
        assert_eq!(pacer.tick(), Some(&999));
    }

    /// Lets the GPU finish each frame the given time after it was submitted.
    fn drawing_stats(times_ms: &[f64]) -> DrawingStats {
        let start = Instant::now();
        let at = |ms: f64| start + Duration::from_secs_f64(ms * MS);
        let mut events: Vec<_> = (times_ms.iter().enumerate())
            .flat_map(|(n, time)| {
                let submitted = 14.0 * n as f64;
                [(at(submitted), false), (at(submitted + time), true)]
            })
            .collect();
        events.sort();
        let mut stats = DrawingStats::default();
        for (time, drawn) in events {
            if drawn {
                stats.drawn(time);
            } else {
                stats.submitted(time);
            }
        }
        stats
    }

    #[test]
    fn drawing_stats_find_what_copies_on_submission_would_miss() {
        // Always behind or never behind: the copies are steady.
        for time in [0.5, 10.0] {
            let stats = drawing_stats(&[time; 100]);
            assert!(stats.uneven <= 1, "{time} ms: {}", stats.uneven);
            assert!((stats.times.sum / 100.0 - time).abs() < 0.01);
        }

        // One frame takes longer than to the next submission: shown a frame later, the
        // one before is shown twice and this one never.
        let mut times = [10.0; 100];
        times[50] = 17.0;
        let stats = drawing_stats(&times);
        assert_eq!(stats.uneven, 1 + 2);
        assert!((stats.times.max - 17.0).abs() < 0.01);

        // Around the time a copy needs to start, every change shows.
        let times: Vec<_> = (0..100).map(|n| [0.5, 3.0][n / 5 % 2]).collect();
        assert!(drawing_stats(&times).uneven >= 19);
    }

    #[test]
    fn drawing_stats_recover_from_a_lost_signal() {
        let start = Instant::now();
        let mut stats = DrawingStats::default();
        for n in 0..100 {
            let submitted = start + Duration::from_millis(14 * n);
            stats.submitted(submitted);
            if n != 50 {
                stats.drawn(submitted + Duration::from_millis(10));
            }
        }
        assert!(stats.times.max < 10.01, "{}", stats.times.max);
    }

    #[test]
    fn more_frames_wait_only_if_needed() {
        let mut pacer = FramePacer::new(PacingMode::Buffered { limit: 4 });
        (0..100).for_each(|n| pacer.push(n));
        for n in 100..200 {
            pacer.tick();
            assert_eq!(pacer.queue.len(), 1);
            pacer.push(n);
        }

        // Two frames late, then all at once.
        pacer.counters = PacerCounters::default();
        for n in [200, 210, 220] {
            (0..3).for_each(|_| {
                pacer.tick();
            });
            (n..n + 3).for_each(|n| pacer.push(n));
        }
        assert_eq!((pacer.counters.repeated, pacer.counters.skipped), (1, 0));
        assert_eq!(pacer.queue.len(), 3);
    }

    #[test]
    fn headset_frames_still_rendering_at_the_next_one_are_counted() {
        let feed = FrameFeed::new(BUFFERED, false);
        for finished_in_time in [true, false, true] {
            feed.mark_rendering();
            if finished_in_time {
                feed.mark_rendered();
            }
            feed.tick(0, 0);
            if !finished_in_time {
                feed.mark_rendered();
            }
        }
        assert_eq!(lock(&feed.state).unfinished, 1);
    }

    #[test]
    fn slot_returns_only_after_last_user_is_done() {
        let pool = SlotPool::new(1);
        let shown = pool.acquire().unwrap();
        let on_gpu = shown.clone();
        drop(shown);
        assert!(pool.acquire().is_none());
        drop(on_gpu);
        assert!(pool.acquire().is_some());
    }
}
