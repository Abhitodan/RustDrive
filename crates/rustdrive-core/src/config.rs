use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineConfig {
    pub enable_read_cache: bool,
    pub enable_scan_resistant_admission: bool,
    pub enable_buffer_pool: bool,
    pub enable_inflight_dedup: bool,
    pub enable_request_consolidation: bool,
    pub enable_write_coalescing: bool,
    pub enable_iocp_backend: bool,
    pub enable_adaptive_queue: bool,
    pub enable_read_ahead: bool,
    pub enable_compression: bool,
    pub enable_adaptive_policy: bool,
    pub enable_integrity_wal: bool,

    pub cache_budget_mb: usize,
    pub dirty_budget_mb: usize,
    pub block_size: usize,
    pub max_queue_depth: usize,
    pub read_ahead_blocks: u32,
    pub direct_backing_io: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            enable_read_cache: true,
            enable_scan_resistant_admission: true,
            enable_buffer_pool: true,
            enable_inflight_dedup: true,
            enable_request_consolidation: true,
            enable_write_coalescing: true,
            enable_iocp_backend: true,
            enable_adaptive_queue: true,
            enable_read_ahead: true,
            // Default OFF per Phase 2 falsification (only beneficial on >=64KB compressible writes)
            enable_compression: false,
            enable_adaptive_policy: true,
            enable_integrity_wal: true,
            cache_budget_mb: 128,
            dirty_budget_mb: 32,
            block_size: 4096,
            max_queue_depth: 64,
            read_ahead_blocks: 4,
            direct_backing_io: false,
        }
    }
}

impl EngineConfig {
    /// Pure passthrough configuration (all optimization modules disabled).
    pub fn passthrough() -> Self {
        Self {
            enable_read_cache: false,
            enable_scan_resistant_admission: false,
            enable_buffer_pool: false,
            enable_inflight_dedup: false,
            enable_request_consolidation: false,
            enable_write_coalescing: false,
            enable_iocp_backend: false,
            enable_adaptive_queue: false,
            enable_read_ahead: false,
            enable_compression: false,
            enable_adaptive_policy: false,
            enable_integrity_wal: false,
            ..Self::default()
        }
    }
}
