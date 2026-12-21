use crate::config::EngineConfig;
use crate::integrity::IntegrityStatus;
use crate::policy::PolicyDecision;
use serde::{Deserialize, Serialize};
use std::sync::atomic::AtomicU64;
use std::time::Instant;

/// Bounded real-time telemetry counters separating logical vs. physical I/O.
pub struct TelemetryCounters {
    started_at: Instant,
    pub logical_read_ops: AtomicU64,
    pub logical_write_ops: AtomicU64,
    pub logical_read_bytes: AtomicU64,
    pub logical_write_bytes: AtomicU64,
    pub physical_read_ops: AtomicU64,
    pub physical_write_ops: AtomicU64,
    pub physical_read_bytes: AtomicU64,
    pub physical_write_bytes: AtomicU64,
    pub flush_ops: AtomicU64,
    pub total_latency_us: AtomicU64,
    pub latency_samples: AtomicU64,
}

impl TelemetryCounters {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            logical_read_ops: AtomicU64::new(0),
            logical_write_ops: AtomicU64::new(0),
            logical_read_bytes: AtomicU64::new(0),
            logical_write_bytes: AtomicU64::new(0),
            physical_read_ops: AtomicU64::new(0),
            physical_write_ops: AtomicU64::new(0),
            physical_read_bytes: AtomicU64::new(0),
            physical_write_bytes: AtomicU64::new(0),
            flush_ops: AtomicU64::new(0),
            total_latency_us: AtomicU64::new(0),
            latency_samples: AtomicU64::new(0),
        }
    }

    pub fn uptime_sec(&self) -> f64 {
        self.started_at.elapsed().as_secs_f64().max(0.001)
    }
}

impl Default for TelemetryCounters {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub mount_point: String,
    pub backing_path: String,
    pub uptime_sec: f64,
    pub logical_read_ops: u64,
    pub logical_write_ops: u64,
    pub logical_iops: f64,
    pub physical_iops: f64,
    pub logical_throughput_mb_s: f64,
    pub physical_throughput_mb_s: f64,
    pub logical_read_mb: f64,
    pub logical_write_mb: f64,
    pub physical_read_mb: f64,
    pub physical_write_mb: f64,
    pub avg_latency_us: f64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub cache_hit_rate_pct: f64,
    pub cache_admissions_rejected: u64,
    pub cache_used_mb: f64,
    pub cache_budget_mb: f64,
    pub dirty_bytes_mb: f64,
    pub buffer_pool_hits: u64,
    pub inflight_dedup_hits: u64,
    pub coalesced_overwrites: u64,
    pub merged_writes: u64,
    pub queue_in_flight: usize,
    pub queue_target_qd: usize,
    pub nvme_ewma_lat_us: u64,
    pub backpressure_waits: u64,
    pub compression_bytes_saved: u64,
    pub policy: PolicyDecision,
    pub integrity: IntegrityStatus,
    pub config: EngineConfig,
}
