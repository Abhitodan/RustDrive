use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActivePolicy {
    Bypass,
    LruFast,
    WTinyLfuScanResistant,
    WriteCoalesceOptimized,
}

impl ActivePolicy {
    pub fn as_str(&self) -> &'static str {
        match self {
            ActivePolicy::Bypass => "Bypass (Scan / Low-Locality)",
            ActivePolicy::LruFast => "LRU Fast (Recency / Phase Shift)",
            ActivePolicy::WTinyLfuScanResistant => "W-TinyLFU (Scan-Resistant)",
            ActivePolicy::WriteCoalesceOptimized => "Write-Coalesce + W-TinyLFU",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyDecision {
    pub active_policy: ActivePolicy,
    pub cache_bypass: bool,
    pub scan_resistant: bool,
    pub write_coalesce_active: bool,
    pub read_ahead_active: bool,
    pub epoch_hit_rate_pct: f64,
    pub epoch_seq_rate_pct: f64,
    pub epoch_write_ratio_pct: f64,
    pub epoch_barrier_ratio_pct: f64,
    pub avg_req_bytes: u64,
    pub transitions: u64,
}

struct EpochState {
    active: ActivePolicy,
    candidate: ActivePolicy,
    candidate_streak: u32,
    transitions: u64,
    last_decision: PolicyDecision,
}

/// Phase 5: Bounded-telemetry adaptive policy engine with hysteresis.
/// Evaluates only once per EPOCH (512 ops) to avoid per-request CPU overhead.
pub struct AdaptivePolicyEngine {
    epoch_ops: AtomicU64,
    epoch_reads: AtomicU64,
    epoch_read_hits: AtomicU64,
    epoch_writes: AtomicU64,
    epoch_barriers: AtomicU64,
    epoch_seq: AtomicU64,
    epoch_bytes: AtomicU64,
    last_block: AtomicU64,
    state: Mutex<EpochState>,
}

const EVAL_EPOCH_OPS: u64 = 512;
const HYSTERESIS_STREAK: u32 = 2;

impl AdaptivePolicyEngine {
    pub fn new() -> Self {
        let initial = PolicyDecision {
            active_policy: ActivePolicy::WTinyLfuScanResistant,
            cache_bypass: false,
            scan_resistant: true,
            write_coalesce_active: true,
            read_ahead_active: true,
            epoch_hit_rate_pct: 0.0,
            epoch_seq_rate_pct: 0.0,
            epoch_write_ratio_pct: 0.0,
            epoch_barrier_ratio_pct: 0.0,
            avg_req_bytes: 4096,
            transitions: 0,
        };
        Self {
            epoch_ops: AtomicU64::new(0),
            epoch_reads: AtomicU64::new(0),
            epoch_read_hits: AtomicU64::new(0),
            epoch_writes: AtomicU64::new(0),
            epoch_barriers: AtomicU64::new(0),
            epoch_seq: AtomicU64::new(0),
            epoch_bytes: AtomicU64::new(0),
            last_block: AtomicU64::new(u64::MAX),
            state: Mutex::new(EpochState {
                active: ActivePolicy::WTinyLfuScanResistant,
                candidate: ActivePolicy::WTinyLfuScanResistant,
                candidate_streak: 0,
                transitions: 0,
                last_decision: initial,
            }),
        }
    }

    #[inline]
    pub fn observe_read(&self, block_idx: u64, bytes: u64, hit: bool) -> Option<PolicyDecision> {
        let prev = self.last_block.swap(block_idx, Ordering::Relaxed);
        if block_idx == prev.wrapping_add(1) {
            self.epoch_seq.fetch_add(1, Ordering::Relaxed);
        }
        self.epoch_reads.fetch_add(1, Ordering::Relaxed);
        if hit {
            self.epoch_read_hits.fetch_add(1, Ordering::Relaxed);
        }
        self.epoch_bytes.fetch_add(bytes, Ordering::Relaxed);
        let n = self.epoch_ops.fetch_add(1, Ordering::Relaxed) + 1;
        if n >= EVAL_EPOCH_OPS {
            return self.evaluate_epoch();
        }
        None
    }

    #[inline]
    pub fn observe_write(&self, bytes: u64, is_barrier: bool) -> Option<PolicyDecision> {
        self.epoch_writes.fetch_add(1, Ordering::Relaxed);
        if is_barrier {
            self.epoch_barriers.fetch_add(1, Ordering::Relaxed);
        }
        self.epoch_bytes.fetch_add(bytes, Ordering::Relaxed);
        let n = self.epoch_ops.fetch_add(1, Ordering::Relaxed) + 1;
        if n >= EVAL_EPOCH_OPS {
            return self.evaluate_epoch();
        }
        None
    }

    fn evaluate_epoch(&self) -> Option<PolicyDecision> {
        let ops = self.epoch_ops.swap(0, Ordering::AcqRel);
        if ops == 0 {
            return None;
        }
        let reads = self.epoch_reads.swap(0, Ordering::Relaxed);
        let hits = self.epoch_read_hits.swap(0, Ordering::Relaxed);
        let writes = self.epoch_writes.swap(0, Ordering::Relaxed);
        let barriers = self.epoch_barriers.swap(0, Ordering::Relaxed);
        let seq = self.epoch_seq.swap(0, Ordering::Relaxed);
        let bytes = self.epoch_bytes.swap(0, Ordering::Relaxed);

        let hit_rate = if reads > 0 {
            hits as f64 / reads as f64
        } else {
            0.0
        };
        let seq_rate = if reads > 0 {
            seq as f64 / reads as f64
        } else {
            0.0
        };
        let write_ratio = writes as f64 / ops as f64;
        let barrier_ratio = if writes > 0 {
            barriers as f64 / writes as f64
        } else {
            0.0
        };
        let avg_req_bytes = bytes / ops;

        // Cost-vs-benefit selection: pick least expensive policy that improves performance
        let proposed = if reads > 32 && (seq_rate > 0.85 || (hit_rate < 0.05 && write_ratio < 0.25))
        {
            // Pure sequential scan or uniform random > cache: bypass read cache
            ActivePolicy::Bypass
        } else if write_ratio >= 0.45 && barrier_ratio < 0.50 {
            // Write-heavy buffered workload: prioritize write coalescing
            ActivePolicy::WriteCoalesceOptimized
        } else if hit_rate > 0.70 && seq_rate < 0.15 {
            // High-locality recency workload: cheaper LRU without CMS overhead
            ActivePolicy::LruFast
        } else {
            // Mixed or scan-prone workload: W-TinyLFU scan resistance
            ActivePolicy::WTinyLfuScanResistant
        };

        let mut st = self.state.lock();
        if proposed != st.active {
            if proposed == st.candidate {
                st.candidate_streak += 1;
                if st.candidate_streak >= HYSTERESIS_STREAK {
                    st.active = proposed;
                    st.candidate_streak = 0;
                    st.transitions += 1;
                }
            } else {
                st.candidate = proposed;
                st.candidate_streak = 1;
            }
        } else {
            st.candidate_streak = 0;
        }

        let decision = PolicyDecision {
            active_policy: st.active,
            cache_bypass: st.active == ActivePolicy::Bypass,
            scan_resistant: matches!(
                st.active,
                ActivePolicy::WTinyLfuScanResistant | ActivePolicy::WriteCoalesceOptimized
            ),
            write_coalesce_active: barrier_ratio < 0.60,
            read_ahead_active: seq_rate >= 0.30 && st.active != ActivePolicy::Bypass,
            epoch_hit_rate_pct: (hit_rate * 10000.0).round() / 100.0,
            epoch_seq_rate_pct: (seq_rate * 10000.0).round() / 100.0,
            epoch_write_ratio_pct: (write_ratio * 10000.0).round() / 100.0,
            epoch_barrier_ratio_pct: (barrier_ratio * 10000.0).round() / 100.0,
            avg_req_bytes,
            transitions: st.transitions,
        };
        st.last_decision = decision.clone();
        Some(decision)
    }

    pub fn current(&self) -> PolicyDecision {
        self.state.lock().last_decision.clone()
    }
}

impl Default for AdaptivePolicyEngine {
    fn default() -> Self {
        Self::new()
    }
}
