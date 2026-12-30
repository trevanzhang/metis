//! Lightweight latency instrumentation for Phase 1A.
//!
//! Two paths are measured:
//! - cold start: process entry -> `main` -> window created -> first frame -> input focused
//! - resident wake: hotkey received -> window visible -> first frame -> first typed character
//!
//! Everything here is pure (apart from `Instant` clocks) and unit-tested so the
//! P50/P95 report format used by `docs/validation/1a-windows.md` is deterministic.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Environment variable that enables benchmark logging (in addition to `--bench-startup`).
pub const BENCH_ENV_VAR: &str = "NEOGENT_BENCH";

/// Returns true when benchmark logging was requested through CLI args or environment.
pub fn bench_enabled_from_args(args: &[String], env_value: Option<&str>) -> bool {
    args.iter().any(|a| a == "--bench-startup")
        || env_value.is_some_and(|v| {
            let v = v.trim().to_ascii_lowercase();
            matches!(v.as_str(), "1" | "true" | "yes" | "on")
        })
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn duration_between(later: Duration, earlier: Duration) -> Option<f64> {
    later.checked_sub(earlier).map(ms)
}

/// Breakdown for one cold start. All stage values are measured relative to
/// the instant the process entered `main`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ColdStartTrace {
    /// OS-reported time from process creation (image load, security scan) to `main`.
    pub process_loading_ms: Option<f64>,
    pub main_entered: Option<Duration>,
    pub window_created: Option<Duration>,
    pub first_frame: Option<Duration>,
    pub input_focused: Option<Duration>,
    pub first_char_received: Option<Duration>,
}

impl ColdStartTrace {
    pub fn started_at(main_entered: Instant) -> (Self, Instant) {
        let trace = Self {
            main_entered: Some(Duration::ZERO),
            ..Default::default()
        };
        (trace, main_entered)
    }

    fn stage_since_start(&self, stage: Option<Duration>) -> Option<f64> {
        stage.map(ms)
    }

    pub fn window_created_ms(&self) -> Option<f64> {
        self.stage_since_start(self.window_created)
    }

    pub fn first_frame_ms(&self) -> Option<f64> {
        self.stage_since_start(self.first_frame)
    }

    pub fn input_focused_ms(&self) -> Option<f64> {
        self.stage_since_start(self.input_focused)
    }

    pub fn first_char_ms(&self) -> Option<f64> {
        self.stage_since_start(self.first_char_received)
    }

    /// Total from process creation (when available) to input focused.
    pub fn total_from_process_to_focus_ms(&self) -> Option<f64> {
        let loading = self.process_loading_ms.unwrap_or(0.0);
        self.input_focused_ms().map(|focus| loading + focus)
    }

    /// One-line structured log suitable for copying into the validation record.
    pub fn to_log_line(&self) -> String {
        fn fmt_opt(v: Option<f64>) -> String {
            v.map(|x| format!("{x:.2}"))
                .unwrap_or_else(|| "n/a".to_string())
        }
        format!(
            "[bench] cold_start process_load_ms={} main_to_window_ms={} main_to_first_frame_ms={} main_to_focus_ms={} main_to_first_char_ms={} total_process_to_focus_ms={}",
            fmt_opt(self.process_loading_ms),
            fmt_opt(self.window_created_ms()),
            fmt_opt(self.first_frame_ms()),
            fmt_opt(self.input_focused_ms()),
            fmt_opt(self.first_char_ms()),
            fmt_opt(self.total_from_process_to_focus_ms()),
        )
    }
}

/// Breakdown for one resident (hotkey) wake. Stages are measured relative to
/// the moment the global hotkey message was received.
#[derive(Debug, Clone)]
pub struct WakeTrace {
    pub hotkey_received: Instant,
    pub window_visible_ms: Option<f64>,
    pub first_frame_ms: Option<f64>,
    pub input_focused_ms: Option<f64>,
    pub first_char_ms: Option<f64>,
    pub trigger: &'static str,
}

impl WakeTrace {
    pub fn new(trigger: &'static str) -> Self {
        Self {
            hotkey_received: Instant::now(),
            window_visible_ms: None,
            first_frame_ms: None,
            input_focused_ms: None,
            first_char_ms: None,
            trigger,
        }
    }

    pub fn mark_window_visible(&mut self) {
        self.window_visible_ms = Some(ms(self.hotkey_received.elapsed()));
    }

    pub fn mark_first_frame(&mut self) {
        self.first_frame_ms = Some(ms(self.hotkey_received.elapsed()));
    }

    pub fn mark_input_focused(&mut self) {
        self.input_focused_ms = Some(ms(self.hotkey_received.elapsed()));
    }

    pub fn mark_first_char(&mut self) {
        self.first_char_ms = Some(ms(self.hotkey_received.elapsed()));
    }

    pub fn to_log_line(&self) -> String {
        fn fmt_opt(v: Option<f64>) -> String {
            v.map(|x| format!("{x:.2}"))
                .unwrap_or_else(|| "n/a".to_string())
        }
        format!(
            "[bench] wake trigger={} hotkey_to_visible_ms={} hotkey_to_first_frame_ms={} hotkey_to_focus_ms={} hotkey_to_first_char_ms={}",
            self.trigger,
            fmt_opt(self.window_visible_ms),
            fmt_opt(self.first_frame_ms),
            fmt_opt(self.input_focused_ms),
            fmt_opt(self.first_char_ms),
        )
    }
}

/// Summary statistics for a set of millisecond samples.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LatencySummary {
    pub count: usize,
    pub failures: usize,
    pub min_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
}

impl LatencySummary {
    pub fn from_samples(samples: &[f64], failures: usize) -> Self {
        if samples.is_empty() {
            return Self {
                count: 0,
                failures,
                ..Default::default()
            };
        }
        let mut sorted: Vec<f64> = samples.iter().copied().filter(|v| v.is_finite()).collect();
        if sorted.is_empty() {
            return Self {
                count: 0,
                failures,
                ..Default::default()
            };
        }
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        Self {
            count: sorted.len(),
            failures,
            min_ms: sorted[0],
            p50_ms: percentile(&sorted, 0.50),
            p95_ms: percentile(&sorted, 0.95),
            max_ms: *sorted.last().unwrap(),
        }
    }

    pub fn to_log_line(&self, label: &str) -> String {
        format!(
            "[bench] {label} n={} failures={} min_ms={:.2} p50_ms={:.2} p95_ms={:.2} max_ms={:.2}",
            self.count, self.failures, self.min_ms, self.p50_ms, self.p95_ms, self.max_ms
        )
    }
}

/// Linear-interpolation percentile (R-7) over an already sorted slice.
pub fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let p = p.clamp(0.0, 1.0);
    if sorted.len() == 1 {
        return sorted[0];
    }
    let rank = p * (sorted.len() - 1) as f64;
    let low = rank.floor() as usize;
    let high = rank.ceil() as usize;
    if low == high {
        return sorted[low];
    }
    let frac = rank - low as f64;
    sorted[low] * (1.0 - frac) + sorted[high] * frac
}

/// Global recorder shared by `main`, the window view and platform callbacks.
pub struct BenchRecorder {
    enabled: bool,
    started_at: Instant,
    cold: Mutex<ColdStartTrace>,
    wake_samples: Mutex<Vec<f64>>,
    wake_failures: Mutex<usize>,
    cold_samples: Mutex<Vec<f64>>,
    first_checkpoint_logged: AtomicBool,
}

impl BenchRecorder {
    pub fn new(enabled: bool) -> Self {
        let now = Instant::now();
        let (trace, _) = ColdStartTrace::started_at(now);
        Self {
            enabled,
            started_at: now,
            cold: Mutex::new(trace),
            wake_samples: Mutex::new(Vec::new()),
            wake_failures: Mutex::new(0),
            cold_samples: Mutex::new(Vec::new()),
            first_checkpoint_logged: AtomicBool::new(false),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn elapsed_since_main(&self) -> Duration {
        self.started_at.elapsed()
    }

    pub fn set_process_loading_ms(&self, millis: f64) {
        if let Ok(mut cold) = self.cold.lock() {
            cold.process_loading_ms = Some(millis);
        }
    }

    fn mark_cold<F: FnOnce(&mut ColdStartTrace, Duration)>(&self, update: F) {
        let elapsed = self.started_at.elapsed();
        if let Ok(mut cold) = self.cold.lock() {
            update(&mut cold, elapsed);
            if self.enabled {
                eprintln!("{}", cold.to_log_line());
            }
        }
    }

    pub fn mark_window_created(&self) {
        self.mark_cold(|trace, elapsed| trace.window_created = Some(elapsed));
    }

    pub fn mark_first_frame(&self) {
        self.mark_cold(|trace, elapsed| {
            if trace.first_frame.is_none() {
                trace.first_frame = Some(elapsed);
                if self.enabled && !self.first_checkpoint_logged.swap(true, Ordering::Relaxed) {
                    // Keep the first-frame log line available even before focus lands.
                }
            }
        });
    }

    pub fn mark_input_focused(&self) {
        self.mark_cold(|trace, elapsed| {
            if trace.input_focused.is_none() {
                trace.input_focused = Some(elapsed);
            }
        });
    }

    pub fn mark_first_char(&self) {
        self.mark_cold(|trace, elapsed| {
            if trace.first_char_received.is_none() {
                trace.first_char_received = Some(elapsed);
            }
        });
    }

    pub fn cold_trace(&self) -> ColdStartTrace {
        self.cold.lock().map(|t| t.clone()).unwrap_or_default()
    }

    /// Records a completed resident wake sample (hotkey -> first test character).
    pub fn record_wake(&self, trace: &WakeTrace) {
        if self.enabled {
            eprintln!("{}", trace.to_log_line());
        }
        if let Some(sample) = trace.first_char_ms
            && let Ok(mut samples) = self.wake_samples.lock()
        {
            samples.push(sample);
        }
    }

    pub fn record_wake_failure(&self) {
        if let Ok(mut failures) = self.wake_failures.lock() {
            *failures += 1;
        }
    }

    pub fn record_cold_sample(&self, main_to_focus_ms: f64) {
        if let Ok(mut samples) = self.cold_samples.lock() {
            samples.push(main_to_focus_ms);
        }
    }

    pub fn wake_summary(&self) -> LatencySummary {
        let samples = self
            .wake_samples
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        let failures = self.wake_failures.lock().map(|f| *f).unwrap_or(0);
        LatencySummary::from_samples(&samples, failures)
    }

    pub fn cold_summary(&self) -> LatencySummary {
        let samples = self
            .cold_samples
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        LatencySummary::from_samples(&samples, 0)
    }

    /// Logs the cold-start and resident summaries. Call when quitting in bench mode.
    pub fn log_final_summary(&self) {
        if !self.enabled {
            return;
        }
        eprintln!("{}", self.cold_trace().to_log_line());
        eprintln!("{}", self.wake_summary().to_log_line("wake_to_first_char"));
        eprintln!("{}", self.cold_summary().to_log_line("cold_main_to_focus"));
    }
}

/// Pure helper to compute a stage delta between two absolute stage marks.
pub fn stage_delta_ms(later: Option<Duration>, earlier: Option<Duration>) -> Option<f64> {
    duration_between(later?, earlier?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bench_flag_parses_cli_and_env() {
        assert!(bench_enabled_from_args(
            &["exe".into(), "--bench-startup".into()],
            None
        ));
        assert!(bench_enabled_from_args(&[], Some("1")));
        assert!(bench_enabled_from_args(&[], Some("TRUE")));
        assert!(!bench_enabled_from_args(&[], Some("0")));
        assert!(!bench_enabled_from_args(&["exe".into()], None));
    }

    #[test]
    fn percentile_interpolates_linearly() {
        let sorted: Vec<f64> = (1..=20).map(|v| v as f64).collect();
        assert!((percentile(&sorted, 0.5) - 10.5).abs() < 1e-9);
        assert!((percentile(&sorted, 0.95) - 19.05).abs() < 1e-9);
        assert_eq!(percentile(&sorted, 0.0), 1.0);
        assert_eq!(percentile(&sorted, 1.0), 20.0);
        assert_eq!(percentile(&[42.0], 0.95), 42.0);
        assert_eq!(percentile(&[], 0.95), 0.0);
    }

    #[test]
    fn latency_summary_computes_p50_p95_max_and_failures() {
        let samples: Vec<f64> = (1..=100).map(|v| v as f64).collect();
        let summary = LatencySummary::from_samples(&samples, 2);
        assert_eq!(summary.count, 100);
        assert_eq!(summary.failures, 2);
        assert_eq!(summary.min_ms, 1.0);
        assert_eq!(summary.max_ms, 100.0);
        assert!((summary.p50_ms - 50.5).abs() < 1e-9);
        assert!((summary.p95_ms - 95.05).abs() < 1e-9);
        let line = summary.to_log_line("wake");
        assert!(line.contains("p50_ms=50.50"));
        assert!(line.contains("p95_ms=95.05"));
        assert!(line.contains("failures=2"));
    }

    #[test]
    fn empty_summary_is_zeroed() {
        let summary = LatencySummary::from_samples(&[], 3);
        assert_eq!(summary.count, 0);
        assert_eq!(summary.failures, 3);
        assert_eq!(summary.p50_ms, 0.0);
    }

    #[test]
    fn cold_trace_breaks_down_stages() {
        let start = Instant::now();
        let (mut trace, _) = ColdStartTrace::started_at(start);
        trace.process_loading_ms = Some(120.0);
        trace.window_created = Some(Duration::from_millis(30));
        trace.first_frame = Some(Duration::from_millis(55));
        trace.input_focused = Some(Duration::from_millis(70));
        assert_eq!(trace.window_created_ms(), Some(30.0));
        assert_eq!(trace.first_frame_ms(), Some(55.0));
        assert_eq!(trace.input_focused_ms(), Some(70.0));
        assert_eq!(trace.total_from_process_to_focus_ms(), Some(190.0));
        let line = trace.to_log_line();
        assert!(line.contains("process_load_ms=120.00"));
        assert!(line.contains("main_to_focus_ms=70.00"));
    }

    #[test]
    fn wake_trace_records_first_char_sample() {
        let mut trace = WakeTrace::new("hotkey");
        trace.window_visible_ms = Some(3.0);
        trace.first_frame_ms = Some(16.0);
        trace.mark_first_char();
        assert!(trace.first_char_ms.unwrap() >= 0.0);
        let line = trace.to_log_line();
        assert!(line.contains("trigger=hotkey"));
        assert!(line.contains("hotkey_to_first_char_ms="));

        let recorder = BenchRecorder::new(false);
        recorder.record_wake(&trace);
        let summary = recorder.wake_summary();
        assert_eq!(summary.count, 1);
    }

    #[test]
    fn stage_delta_requires_both_marks() {
        assert_eq!(
            stage_delta_ms(
                Some(Duration::from_millis(50)),
                Some(Duration::from_millis(20))
            ),
            Some(30.0)
        );
        assert_eq!(stage_delta_ms(None, Some(Duration::from_millis(20))), None);
        assert_eq!(stage_delta_ms(Some(Duration::from_millis(1)), None), None);
    }
}
