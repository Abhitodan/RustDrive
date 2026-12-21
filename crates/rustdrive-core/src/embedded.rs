use crate::cache::{BlockKey, ShardedReadCache};
use crate::ioring::Win11IoRing;
use crate::write_coalesce::WriteCoalescer;
use std::alloc::{Layout, alloc, dealloc};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FlushFileBuffers, OPEN_ALWAYS,
};
use windows::core::PCWSTR;

/// 4 KiB-aligned buffer required for `FILE_FLAG_NO_BUFFERING` direct NVMe I/O.
pub struct AlignedBuf {
    ptr: *mut u8,
    len: usize,
    layout: Layout,
}

unsafe impl Send for AlignedBuf {}
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    pub fn new(len: usize) -> Self {
        let aligned_len = (len.max(4096) + 4095) & !4095;
        let layout = Layout::from_size_align(aligned_len, 4096).unwrap();
        let ptr = unsafe { alloc(layout) };
        assert!(!ptr.is_null(), "AlignedBuf allocation failed");
        unsafe { std::ptr::write_bytes(ptr, 0, aligned_len) };
        Self {
            ptr,
            len: aligned_len,
            layout,
        }
    }

    pub fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        unsafe { dealloc(self.ptr, self.layout) };
    }
}

/// Zero-tollbooth in-process storage engine:
/// 64-shard O(1) S3-FIFO Read Cache + 16-shard WriteCoalescer + Native Win11 IORing
/// over a `FILE_FLAG_NO_BUFFERING` direct NVMe file handle (zero OS page cache double-buffering).
pub struct EmbeddedRustDrive {
    handle: HANDLE,
    file_id: u64,
    pub cache: Arc<ShardedReadCache>,
    pub coalescer: Arc<WriteCoalescer>,
    pub phys_read_bytes: AtomicU64,
    pub phys_write_bytes: AtomicU64,
}

unsafe impl Send for EmbeddedRustDrive {}
unsafe impl Sync for EmbeddedRustDrive {}

impl EmbeddedRustDrive {
    pub fn open(
        path: impl AsRef<Path>,
        cache_budget_mb: usize,
        dirty_budget_mb: usize,
    ) -> std::io::Result<Self> {
        let wide: Vec<u16> = path
            .as_ref()
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_ALWAYS,
                FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED,
                None,
            )
            .map_err(|e| std::io::Error::other(format!("CreateFileW direct failed: {e}")))?
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self {
            handle,
            file_id: 1,
            cache: Arc::new(ShardedReadCache::new(
                cache_budget_mb * 1024 * 1024,
                4096,
                true,
            )),
            coalescer: Arc::new(WriteCoalescer::new(dirty_budget_mb * 1024 * 1024)),
            phys_read_bytes: AtomicU64::new(0),
            phys_write_bytes: AtomicU64::new(0),
        })
    }

    pub fn raw_handle(&self) -> HANDLE {
        self.handle
    }

    /// Zero-tollbooth 4 KiB read: hits 64-shard S3-FIFO RAM cache in ~50 ns; misses use Win11 IORing.
    #[inline]
    pub fn read_block(
        &self,
        ring: &mut Win11IoRing,
        offset: u64,
        out: &mut AlignedBuf,
    ) -> std::io::Result<bool> {
        let blk = offset >> 12;
        let key = BlockKey {
            file_id: self.file_id,
            block_idx: blk,
        };
        if let Some(hit) = self.cache.get(key) {
            out.as_mut_slice()[..4096].copy_from_slice(&hit[..4096]);
            return Ok(true);
        }
        let mut req = [(offset, &mut out.as_mut_slice()[..4096])];
        let got = ring.read_batch(self.handle, &mut req)?;
        self.phys_read_bytes.fetch_add(got, Ordering::Relaxed);
        let arc: Arc<[u8]> = out.as_slice()[..4096].into();
        self.cache.put(key, arc);
        Ok(false)
    }

    /// Batched direct NVMe read via Win11 IORing (single syscall for N concurrent 4K/128K reads).
    pub fn read_batch_direct(
        &self,
        ring: &mut Win11IoRing,
        ops: &mut [(u64, &mut [u8])],
    ) -> std::io::Result<u64> {
        let got = ring.read_batch(self.handle, ops)?;
        self.phys_read_bytes.fetch_add(got, Ordering::Relaxed);
        Ok(got)
    }

    /// Staged write with automatic coalesced 128 KiB IORing flush on budget pressure.
    pub fn write_block(
        &self,
        ring: &mut Win11IoRing,
        offset: u64,
        data: &[u8],
    ) -> std::io::Result<()> {
        self.cache.invalidate_range(self.file_id, offset, data.len());
        if self.coalescer.stage_write(self.file_id, offset, data) {
            self.flush_dirty(ring, false)?;
        }
        Ok(())
    }

    /// Flushes all coalesced dirty extents via batched Win11 IORing writes + optional `FlushFileBuffers`.
    pub fn flush_dirty(&self, ring: &mut Win11IoRing, durable_sync: bool) -> std::io::Result<()> {
        let batches = self.coalescer.drain_file(self.file_id, true);
        if !batches.is_empty() {
            // Copy into 4K-aligned staging buffers for FILE_FLAG_NO_BUFFERING
            let mut aligned_bufs: Vec<(u64, AlignedBuf)> = Vec::with_capacity(batches.len());
            for (off, data) in batches {
                let mut ab = AlignedBuf::new(data.len());
                ab.as_mut_slice()[..data.len()].copy_from_slice(&data);
                aligned_bufs.push((off, ab));
            }
            let refs: Vec<(u64, &[u8])> = aligned_bufs
                .iter()
                .map(|(off, ab)| (*off, ab.as_slice()))
                .collect();
            let wrote = ring.write_batch(self.handle, &refs)?;
            self.phys_write_bytes.fetch_add(wrote, Ordering::Relaxed);
        }
        if durable_sync {
            unsafe {
                FlushFileBuffers(self.handle)
                    .map_err(|e| std::io::Error::other(format!("FlushFileBuffers: {e}")))?;
            }
        }
        Ok(())
    }
}

impl Drop for EmbeddedRustDrive {
    fn drop(&mut self) {
        if !self.handle.is_invalid() && !self.handle.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}
