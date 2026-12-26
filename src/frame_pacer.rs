//! Decides which captured frame each headset frame shows.
//!
//! The game and the headset run on independent clocks, even at the same nominal
//! rate. Sampling "whatever is there" makes jitter decide between repeating and
//! skipping whenever the two are nearly in phase. A small queue with a dead band
//! turns that into one clean repeat or skip per drift period.

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};

/// Waiting frames from which on the oldest ones are skipped.
const OVERFLOW_DEPTH: usize = 3;
/// Hard limit while nobody consumes frames (headset idle).
const MAX_DEPTH: usize = 8;
const STATS_INTERVAL: Duration = Duration::from_secs(10);
/// Longer gaps are pauses (loading, menu), not pacing.
const PAUSE_GAP: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacingMode {
    /// Smooth out jitter through the queue.
    Buffered,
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
            // One frame stays queued after showing one: half way between
            // running empty and overflowing again.
            PacingMode::Buffered if depth >= OVERFLOW_DEPTH => 2,
            PacingMode::Buffered => depth,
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

/// Mean, deviation and maximum of a series of intervals.
#[derive(Default)]
struct IntervalStats {
    last: Option<Instant>,
    count: u32,
    sum: f64,
    sum_squares: f64,
    max: f64,
}

impl IntervalStats {
    fn mark(&mut self, now: Instant) {
        if let Some(last) = self.last.replace(now) {
            let gap = now.duration_since(last);
            if gap <= PAUSE_GAP {
                let ms = gap.as_secs_f64() * 1000.0;
                self.count += 1;
                self.sum += ms;
                self.sum_squares += ms * ms;
                self.max = self.max.max(ms);
            }
        }
    }

    fn take_summary(&mut self) -> String {
        let last = self.last;
        let stats = std::mem::take(self);
        self.last = last;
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
    last_display_time_ns: Option<i64>,
    missed: u64,
    last_report: Instant,
}

/// Connects the capture thread to the render loop.
pub struct FrameFeed {
    state: Mutex<FeedState>,
    headset_period_ns: AtomicU64,
    report: bool,
}

impl FrameFeed {
    pub fn new(mode: PacingMode, report: bool) -> Self {
        Self {
            state: Mutex::new(FeedState {
                pacer: FramePacer::new(mode),
                source: IntervalStats::default(),
                headset: IntervalStats::default(),
                last_display_time_ns: None,
                missed: 0,
                last_report: Instant::now(),
            }),
            headset_period_ns: AtomicU64::new(0),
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
        let frame = state.pacer.tick().cloned().flatten();

        let elapsed = now.duration_since(state.last_report);
        if self.report && elapsed >= STATS_INTERVAL {
            let counters = std::mem::take(&mut state.pacer.counters);
            let missed = std::mem::take(&mut state.missed);
            let source = state.source.take_summary();
            let headset = state.headset.take_summary();
            let mode = state.pacer.mode;
            state.last_report = now;
            drop(state);
            log::info!(
                "Pacing {:?}, {:.1} s: game {}, headset {}, repeated {}, skipped {}, average queue {:.2}, missed headset frames {}",
                mode,
                elapsed.as_secs_f64(),
                source,
                headset,
                counters.repeated,
                counters.skipped,
                counters.depth_sum as f64 / counters.ticks.max(1) as f64,
                missed,
            );
        }
        frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: f64 = 1e-3;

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
        let mut noise = Noise(0x9E37_79B9_7F4A_7C15);
        let mut pacer = FramePacer::new(mode);
        let mut decimator = Decimator::default();
        let origin = Instant::now();
        let period = Duration::from_secs_f64(1.0 / headset_hz);
        let mut arrival = |n: i64| 0.1 + n as f64 / source_hz + noise.next() * jitter_s;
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
        for source_hz in [72.02, 71.98] {
            // 0.02 Hz apart: the phase wraps every 50 s, 12 times in 10 minutes.
            let buffered = simulate(PacingMode::Buffered, source_hz, 72.0, 3.0 * MS, 600.0);
            let slips = uneven(&buffered[720..], 1);
            assert!(slips.len() <= 13, "{source_hz}: {} slips", slips.len());
            assert!(
                slips.windows(2).all(|pair| pair[1] - pair[0] > 72 * 20),
                "{source_hz}: slips cluster at {slips:?}"
            );

            // The behaviour being fixed: the same clocks without the queue.
            let latest = simulate(PacingMode::Latest, source_hz, 72.0, 3.0 * MS, 600.0);
            assert!(uneven(&latest[720..], 1).len() > 20 * slips.len().max(1));
        }
    }

    #[test]
    fn equal_clocks_never_slip_after_settling() {
        let steps = simulate(PacingMode::Buffered, 72.0, 72.0, 3.0 * MS, 300.0);
        assert!(uneven(&steps[720..], 1).is_empty());
    }

    #[test]
    fn double_rate_source_advances_evenly() {
        let steps = simulate(PacingMode::Buffered, 144.0, 72.0, 1.0 * MS, 120.0);
        assert!(uneven(&steps[720..], 2).is_empty());
    }

    #[test]
    fn half_rate_source_never_skips_and_alternates() {
        let steps = simulate(PacingMode::Buffered, 36.0, 72.0, 0.0, 60.0);
        assert!(steps[72..].windows(2).all(|pair| pair[0] + pair[1] == 1));
    }

    #[test]
    fn faster_non_multiple_source_is_not_decimated() {
        let steps = simulate(PacingMode::Buffered, 120.0, 72.0, 1.0 * MS, 60.0);
        assert!(steps[720..].iter().all(|&step| step >= 1));
    }

    #[test]
    fn pause_repeats_last_frame_and_resumes() {
        let mut pacer = FramePacer::new(PacingMode::Buffered);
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
        let mut pacer = FramePacer::new(PacingMode::Buffered);
        (0..1000).for_each(|n| pacer.push(n));
        assert_eq!(pacer.queue.len(), MAX_DEPTH);
        assert_eq!(pacer.tick(), Some(&998));
        assert_eq!(pacer.tick(), Some(&999));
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
