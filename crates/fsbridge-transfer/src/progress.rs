use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

/// Shared, lock-free progress counters (read by the CLI renderer).
pub struct Progress {
    pub bytes_total: AtomicU64,
    pub bytes_done: AtomicU64,
    pub files_total: AtomicU64,
    pub files_done: AtomicU64,
    pub errors: AtomicU64,
    pub cancelled: AtomicBool,
    started: Instant,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProgressSnapshot {
    pub bytes_total: u64,
    pub bytes_done: u64,
    pub files_total: u64,
    pub files_done: u64,
    pub errors: u64,
    pub elapsed_s: f64,
    pub throughput_bps: f64,
    pub eta_s: Option<f64>,
}

impl Default for Progress {
    fn default() -> Self {
        Self {
            bytes_total: AtomicU64::new(0),
            bytes_done: AtomicU64::new(0),
            files_total: AtomicU64::new(0),
            files_done: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            cancelled: AtomicBool::new(false),
            started: Instant::now(),
        }
    }
}

impl Progress {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
    pub fn snapshot(&self) -> ProgressSnapshot {
        let bt = self.bytes_total.load(Ordering::Relaxed);
        let bd = self.bytes_done.load(Ordering::Relaxed);
        let el = self.started.elapsed().as_secs_f64();
        let thr = if el > 0.0 { bd as f64 / el } else { 0.0 };
        ProgressSnapshot {
            bytes_total: bt,
            bytes_done: bd,
            files_total: self.files_total.load(Ordering::Relaxed),
            files_done: self.files_done.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            elapsed_s: el,
            throughput_bps: thr,
            eta_s: (thr > 0.0 && bt >= bd).then(|| (bt - bd) as f64 / thr),
        }
    }
}
