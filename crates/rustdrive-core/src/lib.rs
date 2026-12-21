pub mod buffer_pool;
pub mod cache;
pub mod compression;
pub mod config;
pub mod dedup;
pub mod embedded;
pub mod integrity;
pub mod iocp;
pub mod ioring;
pub mod policy;
pub mod read_ahead;
pub mod singularity;
pub mod telemetry;
pub mod write_coalesce;

use buffer_pool::BufferPool;
use cache::ShardedReadCache;
use compression::AdaptiveCompressor;
use config::EngineConfig;
use dedup::InflightReadDedup;
use integrity::{CrashSafeWal, IntegrityStatus};
use iocp::{AdaptiveQueueController, IocpBackend};
use parking_lot::RwLock;
use policy::AdaptivePolicyEngine;
use read_ahead::ReadAheadTracker;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use telemetry::{TelemetryCounters, TelemetrySnapshot};
use write_coalesce::WriteCoalescer;

pub const FLAG_READ_CACHE: u32 = 1 << 0;
pub const FLAG_BUFFER_POOL: u32 = 1 << 1;
pub const FLAG_INFLIGHT_DEDUP: u32 = 1 << 2;
pub const FLAG_REQUEST_CONSOLIDATION: u32 = 1 << 3;
pub const FLAG_WRITE_COALESCING: u32 = 1 << 4;
pub const FLAG_IOCP_BACKEND: u32 = 1 << 5;
pub const FLAG_ADAPTIVE_QUEUE: u32 = 1 << 6;
pub const FLAG_READ_AHEAD: u32 = 1 << 7;
pub const FLAG_ADAPTIVE_POLICY: u32 = 1 << 8;

fn encode_flags(cfg: &EngineConfig) -> u32 {
    let mut f = 0u32;
    if cfg.enable_read_cache { f |= FLAG_READ_CACHE; }
    if cfg.enable_buffer_pool { f |= FLAG_BUFFER_POOL; }
    if cfg.enable_inflight_dedup { f |= FLAG_INFLIGHT_DEDUP; }
    if cfg.enable_request_consolidation { f |= FLAG_REQUEST_CONSOLIDATION; }
    if cfg.enable_write_coalescing { f |= FLAG_WRITE_COALESCING; }
    if cfg.enable_iocp_backend { f |= FLAG_IOCP_BACKEND; }
    if cfg.enable_adaptive_queue { f |= FLAG_ADAPTIVE_QUEUE; }
    if cfg.enable_read_ahead { f |= FLAG_READ_AHEAD; }
    if cfg.enable_adaptive_policy { f |= FLAG_ADAPTIVE_POLICY; }
    f
}

/// Unified, GUI-independent RustDrive Acceleration Engine.
pub struct RustDriveEngine {
    pub config: RwLock<EngineConfig>,
    pub fast_flags: AtomicU32,
    pub block_size: usize,
    pub cache: ShardedReadCache,
    pub buffer_pool: BufferPool,
    pub dedup: InflightReadDedup,
    pub write_coalescer: WriteCoalescer,
    pub read_ahead: ReadAheadTracker,
    pub compressor: AdaptiveCompressor,
    pub queue_ctrl: AdaptiveQueueController,
    pub iocp: Option<IocpBackend>,
    pub policy: AdaptivePolicyEngine,
    pub wal: Option<CrashSafeWal>,
    pub telemetry: TelemetryCounters,
    mount_point: String,
    backing_path: String,
}

impl RustDriveEngine {
    pub fn new(
        cfg: EngineConfig,
        mount_point: impl Into<String>,
        backing_path: impl AsRef<Path>,
    ) -> std::io::Result<Self> {
        let backing_str = backing_path.as_ref().display().to_string();
        let cache = ShardedReadCache::new(
            cfg.cache_budget_mb * 1024 * 1024,
            cfg.block_size,
            cfg.enable_scan_resistant_admission,
        );
        if !cfg.enable_read_cache {
            cache.set_bypass(true);
        }
        let buffer_pool = BufferPool::new(128 * 1024, 256);
        let dedup = InflightReadDedup::new();
        let write_coalescer = WriteCoalescer::new(cfg.dirty_budget_mb * 1024 * 1024);
        let read_ahead = ReadAheadTracker::new(cfg.read_ahead_blocks);
        let compressor = AdaptiveCompressor::new();
        let queue_ctrl = AdaptiveQueueController::new(cfg.max_queue_depth);
        let iocp = if cfg.enable_iocp_backend {
            IocpBackend::new(0).ok()
        } else {
            None
        };
        let wal = if cfg.enable_integrity_wal {
            let wal_path = backing_path.as_ref().join(".rustdrive_wal.log");
            let w = CrashSafeWal::open(wal_path)?;
            let _ = w.recover()?;
            Some(w)
        } else {
            None
        };

        let fast_flags = AtomicU32::new(encode_flags(&cfg));
        let block_size = cfg.block_size.max(4096);
        Ok(Self {
            config: RwLock::new(cfg),
            fast_flags,
            block_size,
            cache,
            buffer_pool,
            dedup,
            write_coalescer,
            read_ahead,
            compressor,
            queue_ctrl,
            iocp,
            policy: AdaptivePolicyEngine::new(),
            wal,
            telemetry: TelemetryCounters::new(),
            mount_point: mount_point.into(),
            backing_path: backing_str,
        })
    }

    pub fn update_config(&self, new_cfg: EngineConfig) {
        self.fast_flags
            .store(encode_flags(&new_cfg), Ordering::Release);
        self.cache
            .resize_budget(new_cfg.cache_budget_mb * 1024 * 1024);
        self.cache.set_bypass(!new_cfg.enable_read_cache);
        self.cache
            .set_scan_resistant(new_cfg.enable_scan_resistant_admission);
        *self.config.write() = new_cfg;
    }

    #[inline]
    pub fn has_flag(&self, flag: u32) -> bool {
        (self.fast_flags.load(Ordering::Relaxed) & flag) != 0
    }

    pub fn apply_policy_if_enabled(&self, decision: policy::PolicyDecision) {
        let f = self.fast_flags.load(Ordering::Relaxed);
        if (f & FLAG_ADAPTIVE_POLICY) != 0 && (f & FLAG_READ_CACHE) != 0 {
            self.cache.set_bypass(decision.cache_bypass);
            self.cache.set_scan_resistant(decision.scan_resistant);
        }
    }

    pub fn snapshot(&self) -> TelemetrySnapshot {
        let uptime = self.telemetry.uptime_sec();
        let lr_ops = self.telemetry.logical_read_ops.load(Ordering::Relaxed);
        let lw_ops = self.telemetry.logical_write_ops.load(Ordering::Relaxed);
        let pr_ops = self.telemetry.physical_read_ops.load(Ordering::Relaxed);
        let pw_ops = self.telemetry.physical_write_ops.load(Ordering::Relaxed);
        let lr_b = self.telemetry.logical_read_bytes.load(Ordering::Relaxed);
        let lw_b = self.telemetry.logical_write_bytes.load(Ordering::Relaxed);
        let pr_b = self.telemetry.physical_read_bytes.load(Ordering::Relaxed);
        let pw_b = self.telemetry.physical_write_bytes.load(Ordering::Relaxed);
        let lat_sum = self.telemetry.total_latency_us.load(Ordering::Relaxed);
        let lat_cnt = self.telemetry.latency_samples.load(Ordering::Relaxed);

        let (c_hits, c_misses, c_rej) = self.cache.stats();
        let hit_rate = if c_hits + c_misses > 0 {
            (c_hits as f64 / (c_hits + c_misses) as f64) * 100.0
        } else {
            0.0
        };
        let (bp_hits, _) = self.buffer_pool.stats();
        let (co_ov, co_mg) = self.write_coalescer.stats();
        let (q_in, q_tgt, ewma_us, bp_waits) = self.queue_ctrl.snapshot();
        let (comp_in, comp_out, _) = self.compressor.stats();

        let integrity = self.wal.as_ref().map(|w| w.status()).unwrap_or(IntegrityStatus {
            wal_enabled: false,
            wal_records_committed: 0,
            wal_checkpoints: 0,
            checksums_verified: 0,
            checksum_failures: 0,
            recovered_records: 0,
            torn_tail_discarded: 0,
            healthy: true,
        });

        TelemetrySnapshot {
            mount_point: self.mount_point.clone(),
            backing_path: self.backing_path.clone(),
            uptime_sec: (uptime * 100.0).round() / 100.0,
            logical_read_ops: lr_ops,
            logical_write_ops: lw_ops,
            logical_iops: ((lr_ops + lw_ops) as f64 / uptime * 10.0).round() / 10.0,
            physical_iops: ((pr_ops + pw_ops) as f64 / uptime * 10.0).round() / 10.0,
            logical_throughput_mb_s: (((lr_b + lw_b) as f64 / 1048576.0) / uptime * 100.0).round()
                / 100.0,
            physical_throughput_mb_s: (((pr_b + pw_b) as f64 / 1048576.0) / uptime * 100.0)
                .round()
                / 100.0,
            logical_read_mb: (lr_b as f64 / 1048576.0 * 100.0).round() / 100.0,
            logical_write_mb: (lw_b as f64 / 1048576.0 * 100.0).round() / 100.0,
            physical_read_mb: (pr_b as f64 / 1048576.0 * 100.0).round() / 100.0,
            physical_write_mb: (pw_b as f64 / 1048576.0 * 100.0).round() / 100.0,
            avg_latency_us: if lat_cnt > 0 {
                (lat_sum as f64 / lat_cnt as f64 * 10.0).round() / 10.0
            } else {
                0.0
            },
            cache_hits: c_hits,
            cache_misses: c_misses,
            cache_hit_rate_pct: (hit_rate * 100.0).round() / 100.0,
            cache_admissions_rejected: c_rej,
            cache_used_mb: (self.cache.used_bytes() as f64 / 1048576.0 * 100.0).round() / 100.0,
            cache_budget_mb: (self.cache.budget_bytes() as f64 / 1048576.0 * 100.0).round() / 100.0,
            dirty_bytes_mb: (self.write_coalescer.dirty_bytes() as f64 / 1048576.0 * 100.0)
                .round()
                / 100.0,
            buffer_pool_hits: bp_hits,
            inflight_dedup_hits: self.dedup.dedup_hits(),
            coalesced_overwrites: co_ov,
            merged_writes: co_mg,
            queue_in_flight: q_in,
            queue_target_qd: q_tgt,
            nvme_ewma_lat_us: ewma_us,
            backpressure_waits: bp_waits,
            compression_bytes_saved: comp_in.saturating_sub(comp_out),
            policy: self.policy.current(),
            integrity,
            config: self.config.read().clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::BlockKey;
    use crate::integrity::WalOp;
    use rand::Rng;
    use rand::SeedableRng;
    use rand_chacha::ChaCha8Rng;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn test_sharded_cache_scan_resistance_and_invalidation() {
        let cache = ShardedReadCache::new(64 * 4096, 4096, true);
        let hot = BlockKey { file_id: 1, block_idx: 0 };
        let data: Arc<[u8]> = vec![0xAA; 4096].into();
        for _ in 0..10 {
            cache.put(hot, Arc::clone(&data));
            let _ = cache.get(hot);
        }
        // Flood with one-hit scan blocks
        for b in 1000..1500 {
            cache.put(BlockKey { file_id: 2, block_idx: b }, vec![0xBB; 4096].into());
        }
        // Hot block survives scan pollution
        assert!(cache.get(hot).is_some());
        cache.invalidate_range(1, 0, 4096);
        assert!(cache.get(hot).is_none());
    }

    #[test]
    fn test_inflight_read_dedup_singleflight() {
        let dedup = Arc::new(InflightReadDedup::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let key = BlockKey { file_id: 7, block_idx: 42 };

        let mut handles = Vec::new();
        for _ in 0..8 {
            let d = Arc::clone(&dedup);
            let c = Arc::clone(&calls);
            handles.push(std::thread::spawn(move || {
                d.get_or_load(key, || {
                    c.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(25));
                    Ok(vec![0x55u8; 4096].into())
                })
                .unwrap()
            }));
        }
        for h in handles {
            let buf = h.join().unwrap();
            assert_eq!(buf[0], 0x55);
        }
        // Multiple concurrent misses collapsed into 1 (or at most 2 if scheduling skewed) physical read
        assert!(calls.load(Ordering::SeqCst) <= 2);
        assert!(dedup.dedup_hits() >= 6);
    }

    #[test]
    fn test_write_coalescing_and_contiguous_merging() {
        let wc = WriteCoalescer::new(4 * 1024 * 1024);
        // Repeated overwrite to offset 0
        wc.stage_write(1, 0, &[1u8; 4096]);
        wc.stage_write(1, 0, &[2u8; 4096]);
        // Contiguous block at offset 4096
        wc.stage_write(1, 4096, &[3u8; 4096]);

        let mut readback = [0u8; 4096];
        assert!(wc.read_exact(1, 0, &mut readback));
        assert_eq!(readback[0], 2);

        let merged = wc.drain_file(1, true);
        assert_eq!(merged.len(), 1); // 0..4096 and 4096..8192 merged into single 8192B write!
        assert_eq!(merged[0].0, 0);
        assert_eq!(merged[0].1.len(), 8192);
        assert_eq!(merged[0].1[0], 2);
        assert_eq!(merged[0].1[4096], 3);
    }

    #[test]
    fn test_adaptive_compression_auto_bypass() {
        let comp = AdaptiveCompressor::new();
        // Small 4KB payload must auto-bypass (Phase 2 falsification rule)
        assert!(comp.try_compress(&vec![0u8; 4096]).is_none());
        // Large compressible 128KB payload must compress cleanly
        let compressible = vec![b'A'; 128 * 1024];
        let c = comp.try_compress(&compressible).expect("should compress");
        assert!(c.len() < compressible.len() / 2);
        assert_eq!(comp.decompress(&c).unwrap(), compressible);
        // Large incompressible random payload must auto-bypass
        let mut rng = ChaCha8Rng::seed_from_u64(99);
        let mut random_data = vec![0u8; 128 * 1024];
        rng.fill(&mut random_data[..]);
        assert!(comp.try_compress(&random_data).is_none());
    }

    #[test]
    fn test_adaptive_policy_hysteresis_on_scan() {
        let engine = AdaptivePolicyEngine::new();
        // Feed 3 epochs of pure sequential scan -> must transition to Bypass
        let mut bypassed = false;
        for i in 0..2000u64 {
            if let Some(d) = engine.observe_read(i, 4096, false) {
                if d.cache_bypass {
                    bypassed = true;
                }
            }
        }
        assert!(bypassed, "Adaptive policy should bypass pure sequential scans");
    }

    #[test]
    fn test_wal_crash_recovery_and_torn_write_fault_injection() {
        let tmp = std::env::temp_dir().join("rustdrive_wal_crash_test.log");
        let _ = std::fs::remove_file(&tmp);

        {
            let wal = CrashSafeWal::open(&tmp).unwrap();
            wal.append(WalOp::WriteCommit, 0, b"committed_record_1", true).unwrap();
            wal.append(WalOp::WriteCommit, 4096, b"committed_record_2", true).unwrap();
        }

        // Fault injection: simulate power loss / forced termination mid-write (torn tail bytes)
        {
            let mut f = OpenOptions::new().append(true).open(&tmp).unwrap();
            f.write_all(&[0x4C, 0x57, 0x44, 0x52, 0xFF, 0x00, 0x13]).unwrap();
            f.sync_all().unwrap();
        }

        // Reopen and recover: must preserve both committed records and discard torn tail
        {
            let wal = CrashSafeWal::open(&tmp).unwrap();
            let recovered = wal.recover().unwrap();
            assert_eq!(recovered.len(), 2);
            assert_eq!(recovered[0].payload, b"committed_record_1");
            assert_eq!(recovered[1].payload, b"committed_record_2");
            let st = wal.status();
            assert_eq!(st.recovered_records, 2);
            assert_eq!(st.torn_tail_discarded, 1);

            // Subsequent append after recovery must succeed cleanly
            wal.append(WalOp::WriteCommit, 8192, b"post_recovery_3", true).unwrap();
            let recovered2 = wal.recover().unwrap();
            assert_eq!(recovered2.len(), 3);
        }

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_randomized_fault_injection_and_recovery() {
        let tmp = std::env::temp_dir().join("rustdrive_wal_rand_fault.log");
        let mut rng = ChaCha8Rng::seed_from_u64(0xDEAD_BEEF);

        for iter in 0..40u64 {
            let _ = std::fs::remove_file(&tmp);
            let n_commits = rng.random_range(1..12usize);
            let mut expected: Vec<(u64, Vec<u8>)> = Vec::new();

            {
                let wal = CrashSafeWal::open(&tmp).unwrap();
                for k in 0..n_commits {
                    let len = rng.random_range(16..512usize);
                    let mut payload = vec![0u8; len];
                    rng.fill(&mut payload[..]);
                    let off = (k as u64) * 4096;
                    wal.append(WalOp::WriteCommit, off, &payload, false).unwrap();
                    expected.push((off, payload));
                }
            }

            // Inject randomized crash fault at tail: partial header, partial payload, or corrupt bytes
            let fault_kind = iter % 3;
            {
                let mut f = OpenOptions::new().append(true).open(&tmp).unwrap();
                match fault_kind {
                    0 => {
                        // Partial torn header (5 bytes)
                        f.write_all(&[0x4C, 0x57, 0x44, 0x52, 0x01]).unwrap();
                    }
                    1 => {
                        // Valid magic + bogus length + truncated payload
                        let mut bad = [0u8; 32];
                        bad[0..4].copy_from_slice(&0x5244_574Cu32.to_le_bytes());
                        bad[12] = 1;
                        bad[24..28].copy_from_slice(&4096u32.to_le_bytes());
                        f.write_all(&bad).unwrap();
                        f.write_all(&[0xAA; 17]).unwrap();
                    }
                    _ => {
                        // Bit-flipped CRC in trailing record
                        let mut bad = [0u8; 48];
                        bad[0..4].copy_from_slice(&0x5244_574Cu32.to_le_bytes());
                        bad[4..12].copy_from_slice(&999u64.to_le_bytes());
                        bad[12] = 1;
                        bad[24..28].copy_from_slice(&16u32.to_le_bytes());
                        bad[28..32].copy_from_slice(&0x1234_5678u32.to_le_bytes()); // wrong CRC
                        f.write_all(&bad).unwrap();
                    }
                }
            }

            // Recover and verify 100% of committed records survive intact and torn tail is discarded
            let wal = CrashSafeWal::open(&tmp).unwrap();
            let rec = wal.recover().unwrap();
            assert_eq!(rec.len(), expected.len(), "iter={iter} fault={fault_kind}");
            for (r, (exp_off, exp_data)) in rec.iter().zip(expected.iter()) {
                assert_eq!(r.offset, *exp_off);
                assert_eq!(&r.payload, exp_data);
            }
            assert!(wal.status().torn_tail_discarded >= 1);
        }
        let _ = std::fs::remove_file(&tmp);
    }
}
