use std::ffi::c_void;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    BuildIoRingReadFile, BuildIoRingWriteFile, CloseIoRing, CreateIoRing, FILE_WRITE_FLAGS,
    HIORING, IORING_BUFFER_REF, IORING_BUFFER_REF_0, IORING_CQE, IORING_CREATE_FLAGS,
    IORING_HANDLE_REF, IORING_HANDLE_REF_0, IORING_REF_RAW, IORING_VERSION_3,
    IOSQE_FLAGS_NONE, PopIoRingCompletion, SubmitIoRing,
};

/// Native Windows 11 IORing (Version 3) batched async file I/O engine.
/// Submits batches of reads or writes into shared kernel/user SQ/CQ rings in a single syscall.
pub struct Win11IoRing {
    ring: HIORING,
    capacity: u32,
}

unsafe impl Send for Win11IoRing {}

impl Win11IoRing {
    pub fn new(queue_depth: u32) -> std::io::Result<Self> {
        let cap = queue_depth.clamp(16, 1024);
        let ring = unsafe {
            CreateIoRing(IORING_VERSION_3, IORING_CREATE_FLAGS::default(), cap, cap * 2)
                .map_err(|e| std::io::Error::other(format!("CreateIoRing failed: {e}")))?
        };
        Ok(Self {
            ring,
            capacity: cap,
        })
    }

    #[inline]
    fn handle_ref(h: HANDLE) -> IORING_HANDLE_REF {
        IORING_HANDLE_REF {
            Kind: IORING_REF_RAW,
            Handle: IORING_HANDLE_REF_0 { Handle: h },
        }
    }

    #[inline]
    fn buf_ref(ptr: *mut c_void) -> IORING_BUFFER_REF {
        IORING_BUFFER_REF {
            Kind: IORING_REF_RAW,
            Buffer: IORING_BUFFER_REF_0 { Address: ptr },
        }
    }

    /// Submits a batch of `(offset, &mut [u8])` reads on `handle` in a single `SubmitIoRing` call.
    pub fn read_batch(&mut self, handle: HANDLE, ops: &mut [(u64, &mut [u8])]) -> std::io::Result<u64> {
        if ops.is_empty() {
            return Ok(0);
        }
        let mut total_bytes = 0u64;
        let href = Self::handle_ref(handle);

        for chunk in ops.chunks_mut(self.capacity as usize) {
            let n = chunk.len() as u32;
            for (idx, (off, buf)) in chunk.iter_mut().enumerate() {
                unsafe {
                    BuildIoRingReadFile(
                        self.ring,
                        href,
                        Self::buf_ref(buf.as_mut_ptr().cast()),
                        buf.len() as u32,
                        *off,
                        idx,
                        IOSQE_FLAGS_NONE,
                    )
                    .map_err(|e| std::io::Error::other(format!("BuildIoRingReadFile: {e}")))?;
                }
            }

            let mut submitted = 0u32;
            unsafe {
                SubmitIoRing(self.ring, n, u32::MAX, Some(&mut submitted))
                    .map_err(|e| std::io::Error::other(format!("SubmitIoRing: {e}")))?;
            }

            let mut cqe = IORING_CQE::default();
            for _ in 0..submitted {
                let hr = unsafe { PopIoRingCompletion(self.ring, &mut cqe) };
                if hr.is_err() {
                    return Err(std::io::Error::other(format!("PopIoRingCompletion: {hr:?}")));
                }
                if cqe.ResultCode.is_err() {
                    return Err(std::io::Error::other(format!(
                        "IORing read CQE error: {:?}",
                        cqe.ResultCode
                    )));
                }
                total_bytes += cqe.Information as u64;
            }
        }
        Ok(total_bytes)
    }

    /// Submits a batch of `(offset, &[u8])` writes on `handle` in a single `SubmitIoRing` call.
    pub fn write_batch(&mut self, handle: HANDLE, ops: &[(u64, &[u8])]) -> std::io::Result<u64> {
        if ops.is_empty() {
            return Ok(0);
        }
        let mut total_bytes = 0u64;
        let href = Self::handle_ref(handle);

        for chunk in ops.chunks(self.capacity as usize) {
            let n = chunk.len() as u32;
            for (idx, (off, buf)) in chunk.iter().enumerate() {
                unsafe {
                    BuildIoRingWriteFile(
                        self.ring,
                        href,
                        Self::buf_ref(buf.as_ptr() as *mut c_void),
                        buf.len() as u32,
                        *off,
                        FILE_WRITE_FLAGS(0),
                        idx,
                        IOSQE_FLAGS_NONE,
                    )
                    .map_err(|e| std::io::Error::other(format!("BuildIoRingWriteFile: {e}")))?;
                }
            }

            let mut submitted = 0u32;
            unsafe {
                SubmitIoRing(self.ring, n, u32::MAX, Some(&mut submitted))
                    .map_err(|e| std::io::Error::other(format!("SubmitIoRing: {e}")))?;
            }

            let mut cqe = IORING_CQE::default();
            for _ in 0..submitted {
                let hr = unsafe { PopIoRingCompletion(self.ring, &mut cqe) };
                if hr.is_err() {
                    return Err(std::io::Error::other(format!("PopIoRingCompletion: {hr:?}")));
                }
                if cqe.ResultCode.is_err() {
                    return Err(std::io::Error::other(format!(
                        "IORing write CQE error: {:?}",
                        cqe.ResultCode
                    )));
                }
                total_bytes += cqe.Information as u64;
            }
        }
        Ok(total_bytes)
    }
}

impl Drop for Win11IoRing {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseIoRing(self.ring);
        }
    }
}
