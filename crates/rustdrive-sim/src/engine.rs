use crate::model::{FeatureConfig, HardwareProfile};
use crate::policies::{make_policy, PolicyKind};
use crate::workload::{IoOp, OpKind, WorkloadKind};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimMetrics {
    pub workload: String,
    pub policy: String,
    pub feature_profile: String,
    pub total_ops: usize,
    pub read_ops: usize,
    pub write_ops: usize,
    pub flush_ops: usize,
    pub read_hits: usize,
    pub read_hit_rate_pct: f64,
    pub physical_read_ops: usize,
    pub physical_write_ops: usize,
    pub logical_bytes_mb: f64,
    pub physical_bytes_mb: f64,
    pub write_reduction_pct: f64,
    pub prefetches_issued: usize,
    pub prefetches_wasted: usize,
    pub merged_ops: usize,
    pub total_time_ms: f64,
    pub avg_latency_us: f64,
    pub logical_throughput_mb_s: f64,
    pub physical_throughput_mb_s: f64,
    pub cpu_overhead_ms: f64,
    pub delta_vs_bypass_pct: f64,
    pub regressed_vs_bypass: bool,
}

pub fn run_simulation(
    workload_kind: WorkloadKind,
    ops: &[IoOp],
    policy_kind: PolicyKind,
    cache_capacity_blocks: usize,
    hw: &HardwareProfile,
    cfg: &FeatureConfig,
    feature_profile: &str,
) -> SimMetrics {
    let mut cache = make_policy(policy_kind, cache_capacity_blocks);
    let block_bytes = hw.block_size_bytes;

    // Dirty write-consolidation buffer: block_id -> compressible
    let mut dirty_buf: HashMap<u64, bool> = HashMap::with_capacity(cfg.dirty_buffer_blocks);
    // Track prefetched blocks to measure wasted read-ahead
    let mut prefetched_unused: HashSet<u64> = HashSet::new();

    let mut read_ops = 0usize;
    let mut write_ops = 0usize;
    let mut flush_ops = 0usize;
    let mut read_hits = 0usize;
    let mut physical_read_ops = 0usize;
    let mut physical_write_ops = 0usize;
    let mut logical_bytes = 0u64;
    let mut physical_bytes = 0u64;
    let mut prefetches_issued = 0usize;
    let mut merged_ops = 0usize;

    let mut total_time_us = 0.0f64;
    let mut cpu_overhead_us = 0.0f64;

    let mut last_read_block: Option<u64> = None;
    let mut seq_streak: u32 = 0;

    let flush_dirty_buffer = |dirty: &mut HashMap<u64, bool>,
                              phys_writes: &mut usize,
                              phys_bytes: &mut u64,
                              total_us: &mut f64,
                              cpu_us: &mut f64,
                              merged: &mut usize,
                              qd: u32| {
        if dirty.is_empty() {
            return;
        }
        let mut keys: Vec<(u64, bool)> = dirty.drain().collect();
        keys.sort_unstable_by_key(|&(k, _)| k);

        // Coalesce contiguous dirty runs if request merging is enabled
        let mut i = 0;
        while i < keys.len() {
            let mut run_len = 1usize;
            let comp = keys[i].1;
            if cfg.enable_request_merging {
                while i + run_len < keys.len()
                    && keys[i + run_len].0 == keys[i + run_len - 1].0 + 1
                    && run_len < 32
                {
                    run_len += 1;
                }
                if run_len > 1 {
                    *merged += run_len - 1;
                }
            }
            let raw_bytes = (run_len as u64) * block_bytes;
            let (io_bytes, comp_cpu) = if cfg.enable_compression {
                let ratio = if comp {
                    hw.compressible_ratio
                } else {
                    hw.incompressible_ratio
                };
                (
                    ((raw_bytes as f64) * ratio).ceil() as u64,
                    hw.compress_us(raw_bytes),
                )
            } else {
                (raw_bytes, 0.0)
            };
            *phys_writes += 1;
            *phys_bytes += io_bytes;
            *cpu_us += comp_cpu;
            *total_us += comp_cpu + hw.nvme_write_us(io_bytes, qd, run_len > 1);
            i += run_len;
        }
    };

    for op in ops {
        // Every user-mode WinFsp request pays IPC round-trip + user buffer copy
        total_time_us += hw.winfsp_ipc_roundtrip_us;

        match op.kind {
            OpKind::Read => {
                read_ops += 1;
                logical_bytes += block_bytes;

                let is_seq = match last_read_block {
                    Some(prev) if op.block_id == prev.wrapping_add(1) => {
                        seq_streak = seq_streak.saturating_add(1);
                        true
                    }
                    _ => {
                        seq_streak = 0;
                        false
                    }
                };
                last_read_block = Some(op.block_id);

                // Check dirty buffer first (read-your-own-writes consistency!)
                if dirty_buf.contains_key(&op.block_id) {
                    read_hits += 1;
                    let c = hw.memcpy_us(block_bytes) + 0.10;
                    cpu_overhead_us += c;
                    total_time_us += c;
                    continue;
                }

                let lookup_cpu = if cache.is_bypassed() {
                    PolicyKind::Bypass.cpu_overhead_us()
                } else {
                    policy_kind.cpu_overhead_us()
                };
                cpu_overhead_us += lookup_cpu;
                total_time_us += lookup_cpu;

                let hit = cache.access(op.block_id, false);
                if hit {
                    read_hits += 1;
                    prefetched_unused.remove(&op.block_id);
                    let cp = hw.memcpy_us(block_bytes);
                    cpu_overhead_us += cp;
                    total_time_us += cp;
                } else {
                    // Physical NVMe read
                    let (io_bytes, decomp_cpu) = if cfg.enable_compression {
                        let ratio = if op.compressible {
                            hw.compressible_ratio
                        } else {
                            hw.incompressible_ratio
                        };
                        (
                            ((block_bytes as f64) * ratio).ceil() as u64,
                            hw.decompress_us(block_bytes),
                        )
                    } else {
                        (block_bytes, 0.0)
                    };

                    physical_read_ops += 1;
                    physical_bytes += io_bytes;
                    let cp = hw.memcpy_us(block_bytes) + decomp_cpu;
                    cpu_overhead_us += cp;
                    total_time_us += cp + hw.nvme_read_us(io_bytes, op.queue_depth, is_seq);

                    // Optional sequential read-ahead (triggers after 3 consecutive sequential reads)
                    if cfg.enable_read_ahead && seq_streak >= 3 && !cache.is_bypassed() {
                        let ra_n = cfg.read_ahead_blocks as u64;
                        let ra_bytes = ra_n * block_bytes;
                        let (phys_ra_bytes, ra_decomp) = if cfg.enable_compression {
                            let ratio = if op.compressible {
                                hw.compressible_ratio
                            } else {
                                hw.incompressible_ratio
                            };
                            (
                                ((ra_bytes as f64) * ratio).ceil() as u64,
                                hw.decompress_us(ra_bytes),
                            )
                        } else {
                            (ra_bytes, 0.0)
                        };
                        physical_read_ops += 1;
                        physical_bytes += phys_ra_bytes;
                        cpu_overhead_us += ra_decomp;
                        // Prefetch issued as single merged sequential I/O
                        total_time_us +=
                            ra_decomp + hw.nvme_read_us(phys_ra_bytes, op.queue_depth, true);
                        for k in 1..=ra_n {
                            let target = op.block_id + k;
                            cache.insert_if_admitted(target);
                            prefetched_unused.insert(target);
                            prefetches_issued += 1;
                        }
                    }
                }
            }
            OpKind::Write => {
                write_ops += 1;
                logical_bytes += block_bytes;

                // Keep read cache coherent with latest write
                cache.invalidate(op.block_id);
                let cp = hw.memcpy_us(block_bytes);
                cpu_overhead_us += cp;
                total_time_us += cp;

                if cfg.enable_write_consolidation {
                    dirty_buf.insert(op.block_id, op.compressible);
                    if dirty_buf.len() >= cfg.dirty_buffer_blocks {
                        flush_dirty_buffer(
                            &mut dirty_buf,
                            &mut physical_write_ops,
                            &mut physical_bytes,
                            &mut total_time_us,
                            &mut cpu_overhead_us,
                            &mut merged_ops,
                            op.queue_depth,
                        );
                    }
                } else {
                    let (io_bytes, comp_cpu) = if cfg.enable_compression {
                        let ratio = if op.compressible {
                            hw.compressible_ratio
                        } else {
                            hw.incompressible_ratio
                        };
                        (
                            ((block_bytes as f64) * ratio).ceil() as u64,
                            hw.compress_us(block_bytes),
                        )
                    } else {
                        (block_bytes, 0.0)
                    };
                    physical_write_ops += 1;
                    physical_bytes += io_bytes;
                    cpu_overhead_us += comp_cpu;
                    total_time_us += comp_cpu + hw.nvme_write_us(io_bytes, op.queue_depth, false);
                }
            }
            OpKind::Flush => {
                flush_ops += 1;
                // Durability barrier: MUST flush all dirty writes before acknowledging!
                flush_dirty_buffer(
                    &mut dirty_buf,
                    &mut physical_write_ops,
                    &mut physical_bytes,
                    &mut total_time_us,
                    &mut cpu_overhead_us,
                    &mut merged_ops,
                    op.queue_depth,
                );
                total_time_us += hw.nvme_flush_barrier_us;
            }
        }
    }

    // Final graceful unmount flush: no acknowledged write may be lost
    flush_dirty_buffer(
        &mut dirty_buf,
        &mut physical_write_ops,
        &mut physical_bytes,
        &mut total_time_us,
        &mut cpu_overhead_us,
        &mut merged_ops,
        16,
    );

    let total_ops = ops.len();
    let total_sec = (total_time_us / 1e6).max(1e-9);
    let logical_mb = (logical_bytes as f64) / (1024.0 * 1024.0);
    let physical_mb = (physical_bytes as f64) / (1024.0 * 1024.0);
    let read_hit_rate_pct = if read_ops > 0 {
        (read_hits as f64 / read_ops as f64) * 100.0
    } else {
        0.0
    };
    let write_reduction_pct = if write_ops > 0 {
        (1.0 - (physical_write_ops as f64 / write_ops as f64)) * 100.0
    } else {
        0.0
    };

    SimMetrics {
        workload: workload_kind.name().to_string(),
        policy: policy_kind.name().to_string(),
        feature_profile: feature_profile.to_string(),
        total_ops,
        read_ops,
        write_ops,
        flush_ops,
        read_hits,
        read_hit_rate_pct: (read_hit_rate_pct * 100.0).round() / 100.0,
        physical_read_ops,
        physical_write_ops,
        logical_bytes_mb: (logical_mb * 100.0).round() / 100.0,
        physical_bytes_mb: (physical_mb * 100.0).round() / 100.0,
        write_reduction_pct: (write_reduction_pct * 100.0).round() / 100.0,
        prefetches_issued,
        prefetches_wasted: prefetched_unused.len(),
        merged_ops,
        total_time_ms: (total_time_us / 1000.0 * 100.0).round() / 100.0,
        avg_latency_us: ((total_time_us / total_ops.max(1) as f64) * 100.0).round() / 100.0,
        logical_throughput_mb_s: ((logical_mb / total_sec) * 100.0).round() / 100.0,
        physical_throughput_mb_s: ((physical_mb / total_sec) * 100.0).round() / 100.0,
        cpu_overhead_ms: (cpu_overhead_us / 1000.0 * 100.0).round() / 100.0,
        delta_vs_bypass_pct: 0.0,
        regressed_vs_bypass: false,
    }
}
