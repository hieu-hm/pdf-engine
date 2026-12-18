//! Counters for `/metrics` (Prometheus text format).

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Default)]
pub struct Metrics {
    pub renders_ok: AtomicU64,
    pub renders_failed: AtomicU64,
    pub renders_missing: AtomicU64,
    pub pages: AtomicU64,
    pub records: AtomicU64,
    pub render_ms: AtomicU64,
    pub assets_put: AtomicU64,
    pub assets_put_bytes: AtomicU64,
    pub requests_served: AtomicU64,
    pub requests_refused: AtomicU64,
}

pub struct Gauges {
    pub tabs: usize,
    pub busy: usize,
    pub browsers: usize,
    pub cache_bytes: u64,
}

impl Metrics {
    pub fn render(&self, gauges: &Gauges) -> String {
        let get = |c: &AtomicU64| c.load(Ordering::Relaxed);
        let mut out = String::new();
        let mut line = |name: &str, kind: &str, help: &str, value: String| {
            let _ = writeln!(out, "# HELP pdf_engine_{name} {help}\n# TYPE pdf_engine_{name} {kind}\npdf_engine_{name} {value}");
        };
        line("renders_ok_total", "counter", "Jobs printed.", get(&self.renders_ok).to_string());
        line("renders_failed_total", "counter", "Jobs that failed or timed out.", get(&self.renders_failed).to_string());
        line("renders_missing_total", "counter", "Jobs answered 409 (resources missing).", get(&self.renders_missing).to_string());
        line("records_total", "counter", "Records printed.", get(&self.records).to_string());
        line("pages_total", "counter", "Pages printed.", get(&self.pages).to_string());
        line("render_seconds_total", "counter", "Time spent printing.", format!("{:.3}", get(&self.render_ms) as f64 / 1000.0));
        line("assets_uploaded_total", "counter", "Assets uploaded.", get(&self.assets_put).to_string());
        line("assets_uploaded_bytes_total", "counter", "Bytes of assets uploaded.", get(&self.assets_put_bytes).to_string());
        line("requests_served_total", "counter", "Page requests answered from the cache.", get(&self.requests_served).to_string());
        line("requests_refused_total", "counter", "Page requests refused.", get(&self.requests_refused).to_string());
        line("tabs", "gauge", "Documents that may be in work at once.", gauges.tabs.to_string());
        line("tabs_busy", "gauge", "Documents in work.", gauges.busy.to_string());
        line("browsers_alive", "gauge", "Chrome processes running.", gauges.browsers.to_string());
        line("cache_bytes", "gauge", "Size of the asset cache.", gauges.cache_bytes.to_string());
        out
    }
}
