use serde::{Deserialize, Serialize};

/// Hardware & system cost model calibrated directly from Phase 1b DiskSpd measurements
/// on KIOXIA BG6 1024 GB NVMe SSD (Windows 11, i9-13900HX, 32 GiB DDR5-4800).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareProfile {
    pub device_name: String,
    pub block_size_bytes: u64,
    /// Measured 4K QD=1 direct random read latency (us)
    pub nvme_read_4k_qd1_us: f64,
    /// Measured 4K QD=32 direct random read avg latency (us)
    pub nvme_read_4k_high_qd_us: f64,
    /// Measured sustained sequential read ceiling (MB/s)
    pub nvme_seq_read_mb_s: f64,
    /// Measured sustained sequential write ceiling (MB/s) — TLC post-SLC on 92.6%-full drive
    pub nvme_seq_write_mb_s: f64,
    /// Measured 4K QD=1 direct random write latency (us)
    pub nvme_write_4k_qd1_us: f64,
    /// Measured 4K QD=32 direct random write avg latency (us)
    pub nvme_write_4k_high_qd_us: f64,
    /// Durable flush / FUA barrier cost (us)
    pub nvme_flush_barrier_us: f64,
    /// Estimated WinFsp kernel <-> user-mode IRP marshaling round-trip (us)
    pub winfsp_ipc_roundtrip_us: f64,
    /// Effective DDR5-4800 single-stream memory-copy bandwidth (GB/s)
    pub ram_memcpy_gb_s: f64,
    /// Single-core LZ4 compression throughput (MB/s)
    pub lz4_compress_mb_s: f64,
    /// Single-core LZ4 decompression throughput (MB/s)
    pub lz4_decompress_mb_s: f64,
    /// Compressed size ratio for compressible data (0.40 = 2.5x compression)
    pub compressible_ratio: f64,
    /// Compressed size ratio for incompressible data (1.01 = 1% framing overhead)
    pub incompressible_ratio: f64,
}

impl Default for HardwareProfile {
    fn default() -> Self {
        Self {
            device_name: "NVMe BG6 KIOXIA 1024GB (FW 11500107, Intel RST VMD A77F)".to_string(),
            block_size_bytes: 4096,
            nvme_read_4k_qd1_us: 95.0,
            nvme_read_4k_high_qd_us: 140.0,
            nvme_seq_read_mb_s: 4838.79,
            nvme_seq_write_mb_s: 709.44,
            nvme_write_4k_qd1_us: 22.0,
            nvme_write_4k_high_qd_us: 730.0,
            nvme_flush_barrier_us: 180.0,
            winfsp_ipc_roundtrip_us: 12.0,
            ram_memcpy_gb_s: 28.0,
            lz4_compress_mb_s: 650.0,
            lz4_decompress_mb_s: 2800.0,
            compressible_ratio: 0.40,
            incompressible_ratio: 1.01,
        }
    }
}

impl HardwareProfile {
    /// Memory copy cost in microseconds for `bytes`.
    pub fn memcpy_us(&self, bytes: u64) -> f64 {
        let gb = (bytes as f64) / 1e9;
        (gb / self.ram_memcpy_gb_s) * 1e6
    }

    /// Physical NVMe read service time (us) given request size in bytes and queue depth.
    pub fn nvme_read_us(&self, bytes: u64, qd: u32, sequential: bool) -> f64 {
        let qd_f = (qd.max(1) as f64).min(64.0);
        let base_lat = if sequential {
            // Sequential transfers amortize latency into bandwidth
            let mb = (bytes as f64) / (1024.0 * 1024.0);
            15.0 + (mb / self.nvme_seq_read_mb_s) * 1e6
        } else {
            // Interpolate 4K latency from QD=1 (95 us) to QD=32 (140 us) + transfer time
            let frac = ((qd_f - 1.0) / 31.0).clamp(0.0, 1.0);
            let per_io = self.nvme_read_4k_qd1_us
                + frac * (self.nvme_read_4k_high_qd_us - self.nvme_read_4k_qd1_us);
            let extra_bytes = bytes.saturating_sub(self.block_size_bytes) as f64;
            let transfer_us = (extra_bytes / (1024.0 * 1024.0) / self.nvme_seq_read_mb_s) * 1e6;
            per_io + transfer_us
        };
        // Effective wall-clock per op improves with NVMe concurrency up to ~16x effective lanes
        let concurrency_factor = qd_f.powf(0.75).min(24.0);
        base_lat / concurrency_factor
    }

    /// Physical NVMe write service time (us) given request size in bytes and queue depth.
    pub fn nvme_write_us(&self, bytes: u64, qd: u32, sequential: bool) -> f64 {
        let qd_f = (qd.max(1) as f64).min(64.0);
        let base_lat = if sequential {
            let mb = (bytes as f64) / (1024.0 * 1024.0);
            25.0 + (mb / self.nvme_seq_write_mb_s) * 1e6
        } else {
            let frac = ((qd_f - 1.0) / 31.0).clamp(0.0, 1.0);
            let per_io = self.nvme_write_4k_qd1_us
                + frac * (self.nvme_write_4k_high_qd_us - self.nvme_write_4k_qd1_us);
            let extra_bytes = bytes.saturating_sub(self.block_size_bytes) as f64;
            let transfer_us = (extra_bytes / (1024.0 * 1024.0) / self.nvme_seq_write_mb_s) * 1e6;
            per_io + transfer_us
        };
        // Write concurrency saturates faster due to TLC GC/SLC pressure (measured 45K -> 101K IOPS)
        let concurrency_factor = qd_f.powf(0.45).min(6.0);
        base_lat / concurrency_factor
    }

    /// CPU time (us) to compress `bytes` with LZ4.
    pub fn compress_us(&self, bytes: u64) -> f64 {
        let mb = (bytes as f64) / (1024.0 * 1024.0);
        (mb / self.lz4_compress_mb_s) * 1e6
    }

    /// CPU time (us) to decompress `bytes` with LZ4.
    pub fn decompress_us(&self, bytes: u64) -> f64 {
        let mb = (bytes as f64) / (1024.0 * 1024.0);
        (mb / self.lz4_decompress_mb_s) * 1e6
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct FeatureConfig {
    pub enable_read_ahead: bool,
    pub read_ahead_blocks: u32,
    pub enable_request_merging: bool,
    pub enable_write_consolidation: bool,
    pub dirty_buffer_blocks: usize,
    pub enable_compression: bool,
}

impl Default for FeatureConfig {
    fn default() -> Self {
        Self {
            enable_read_ahead: false,
            read_ahead_blocks: 4,
            enable_request_merging: false,
            enable_write_consolidation: false,
            dirty_buffer_blocks: 512,
            enable_compression: false,
        }
    }
}
