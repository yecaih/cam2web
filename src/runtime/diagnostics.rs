use serde::Serialize;
use std::{
    collections::VecDeque,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const RATE_WINDOW: Duration = Duration::from_secs(1);

#[derive(Default, Clone)]
pub(super) struct RateWindow {
    timestamps: VecDeque<Instant>,
}

impl RateWindow {
    pub(super) fn record(&mut self, now: Instant) {
        self.timestamps.push_back(now);
        self.prune(now);
    }

    pub(super) fn rate(&mut self, now: Instant) -> f64 {
        self.prune(now);
        self.timestamps.len() as f64 / RATE_WINDOW.as_secs_f64()
    }

    fn prune(&mut self, now: Instant) {
        let cutoff = now.checked_sub(RATE_WINDOW).unwrap_or(now);
        while self
            .timestamps
            .front()
            .is_some_and(|timestamp| *timestamp < cutoff)
        {
            self.timestamps.pop_front();
        }
    }
}

#[derive(Default, Clone, Serialize)]
pub(super) struct Diagnostics {
    pub(super) captured_count: u64,
    pub(super) output_count: u64,
    pub(super) dropped_count: u64,
    pub(super) invalid_capture_count: u64,
    pub(super) processing_error_count: u64,
    pub(super) last_capture_unix_ms: Option<u64>,
    pub(super) last_output_unix_ms: Option<u64>,
    pub(super) last_processing_ms: Option<f64>,
    pub(super) last_encode_ms: Option<f64>,
    pub(super) capture_fps: f64,
    pub(super) output_fps: f64,
    #[serde(skip)]
    pub(super) capture_rate: RateWindow,
    #[serde(skip)]
    pub(super) output_rate: RateWindow,
    pub(super) last_sequence: Option<u32>,
    pub(super) last_processing_error: Option<String>,
    pub(super) last_capture_error: Option<String>,
}

pub(super) fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
