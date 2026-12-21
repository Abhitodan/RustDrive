use crate::path_guard::{path_to_u16, resolve_safe_path};
use rustdrive_core::{
    FLAG_ADAPTIVE_QUEUE, FLAG_BUFFER_POOL, FLAG_INFLIGHT_DEDUP, FLAG_IOCP_BACKEND,
    FLAG_READ_AHEAD, FLAG_READ_CACHE, FLAG_REQUEST_CONSOLIDATION, FLAG_WRITE_COALESCING,
    RustDriveEngine,
};
use rustdrive_core::cache::BlockKey;
use rustdrive_core::integrity::WalOp;
use rustdrive_core::iocp::IocpBackend;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;
use widestring::{U16CStr, U16CString};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_DIR_NOT_EMPTY,
    ERROR_DISK_FULL, ERROR_FILE_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_HANDLE_EOF,
    ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_NAME, ERROR_INVALID_PARAMETER,
    ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION, FILETIME, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, STATUS_ACCESS_DENIED, STATUS_BUFFER_OVERFLOW,
    STATUS_DIRECTORY_NOT_EMPTY, STATUS_DISK_FULL, STATUS_END_OF_FILE,
    STATUS_INVALID_PARAMETER, STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_INVALID,
    STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND, STATUS_SHARING_VIOLATION,
    STATUS_UNSUCCESSFUL, WIN32_ERROR,
};
use windows::Win32::Security::{
    DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION, GetFileSecurityW,
    GetKernelObjectSecurity, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    SECURITY_ATTRIBUTES, SetKernelObjectSecurity,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW, DeleteFileW,
    FILE_ALLOCATION_INFO, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_BASIC_INFO,
    FILE_DISPOSITION_INFO, FILE_END_OF_FILE_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OVERLAPPED, FILE_FLAG_WRITE_THROUGH,
    FILE_FLAGS_AND_ATTRIBUTES as WIN_FILE_FLAGS, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FindClose, FindFirstFileW, FindNextFileW, FlushFileBuffers,
    GetDiskFreeSpaceExW, GetFileAttributesW, GetFileInformationByHandle, INVALID_FILE_ATTRIBUTES,
    MOVEFILE_REPLACE_EXISTING, MoveFileExW, OPEN_EXISTING, ReadFile, RemoveDirectoryW,
    SetFileInformationByHandle, WIN32_FIND_DATAW, WriteFile,
};
use windows::Win32::System::IO::OVERLAPPED;
use windows::core::PCWSTR;
use winfsp::FspError;
use winfsp::constants::FspCleanupFlags;
use winfsp::filesystem::{
    DirBuffer, DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext,
    ModificationDescriptor, OpenFileInfo, VolumeInfo, WideNameInfo,
};

type FileAccessRights = u32;
type FileFlagsAndAttributes = u32;

const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
const FILE_WRITE_THROUGH_OPT: u32 = 0x0000_0002;
const FILE_DELETE_ON_CLOSE: u32 = 0x0000_1000;

fn win32_to_fsp(err: WIN32_ERROR) -> FspError {
    let status = match err {
        ERROR_FILE_NOT_FOUND => STATUS_OBJECT_NAME_NOT_FOUND,
        ERROR_PATH_NOT_FOUND => STATUS_OBJECT_PATH_NOT_FOUND,
        ERROR_ACCESS_DENIED => STATUS_ACCESS_DENIED,
        ERROR_SHARING_VIOLATION => STATUS_SHARING_VIOLATION,
        ERROR_FILE_EXISTS | ERROR_ALREADY_EXISTS => STATUS_OBJECT_NAME_COLLISION,
        ERROR_DIR_NOT_EMPTY => STATUS_DIRECTORY_NOT_EMPTY,
        ERROR_DISK_FULL => STATUS_DISK_FULL,
        ERROR_HANDLE_EOF => STATUS_END_OF_FILE,
        ERROR_INSUFFICIENT_BUFFER => STATUS_BUFFER_OVERFLOW,
        ERROR_INVALID_NAME => STATUS_OBJECT_NAME_INVALID,
        ERROR_INVALID_PARAMETER => STATUS_INVALID_PARAMETER,
        _ => STATUS_UNSUCCESSFUL,
    };
    FspError::NTSTATUS(status.0)
}

fn last_err() -> FspError {
    win32_to_fsp(unsafe { GetLastError() })
}

#[inline]
fn ft_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

fn fill_file_info_from_handle(handle: HANDLE, out: &mut FileInfo) -> winfsp::Result<()> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe {
        GetFileInformationByHandle(handle, &mut info).map_err(|_| last_err())?;
    }
    let file_size = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
    out.file_attributes = info.dwFileAttributes;
    out.reparse_tag = 0;
    out.file_size = file_size;
    out.allocation_size = (file_size + 4095) & !4095;
    out.creation_time = ft_to_u64(info.ftCreationTime);
    out.last_access_time = ft_to_u64(info.ftLastAccessTime);
    out.last_write_time = ft_to_u64(info.ftLastWriteTime);
    out.change_time = out.last_write_time;
    out.index_number = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
    out.hard_links = 0;
    out.ea_size = 0;
    Ok(())
}

pub struct PassthroughHandle {
    pub handle: HANDLE,
    pub path: PathBuf,
    pub file_id: u64,
    pub is_dir: bool,
    pub overlapped: bool,
    pub write_through: bool,
    pub cached_size: AtomicU64,
    pub dir_buffer: DirBuffer,
    pub delete_on_close: AtomicBool,
}

unsafe impl Send for PassthroughHandle {}
unsafe impl Sync for PassthroughHandle {}

impl Drop for PassthroughHandle {
    fn drop(&mut self) {
        if !self.handle.is_invalid() && !self.handle.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

pub struct PassthroughFs {
    root: PathBuf,
    root_u16: U16CString,
    min_free_bytes: u64,
    pub engine: Arc<RustDriveEngine>,
}

impl PassthroughFs {
    pub fn new(
        root: PathBuf,
        min_free_bytes: u64,
        engine: Arc<RustDriveEngine>,
    ) -> std::io::Result<Self> {
        std::fs::create_dir_all(&root)?;
        let canon = std::fs::canonicalize(&root)?;
        let clean = canon
            .to_str()
            .and_then(|s| s.strip_prefix(r"\\?\"))
            .map(PathBuf::from)
            .unwrap_or(canon);
        let root_u16 = U16CString::from_os_str(clean.as_os_str())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()))?;
        Ok(Self {
            root: clean,
            root_u16,
            min_free_bytes,
            engine,
        })
    }

    fn query_disk_space(&self) -> winfsp::Result<(u64, u64)> {
        let mut free_avail = 0u64;
        let mut total = 0u64;
        let mut total_free = 0u64;
        unsafe {
            GetDiskFreeSpaceExW(
                PCWSTR(self.root_u16.as_ptr()),
                Some(&mut free_avail),
                Some(&mut total),
                Some(&mut total_free),
            )
            .map_err(|_| last_err())?;
        }
        Ok((total, free_avail))
    }

    fn check_space_for_write(&self, write_len: u64) -> winfsp::Result<()> {
        if self.min_free_bytes == 0 {
            return Ok(());
        }
        let (_, free_avail) = self.query_disk_space()?;
        if free_avail <= self.min_free_bytes.saturating_add(write_len) {
            return Err(FspError::NTSTATUS(STATUS_DISK_FULL.0));
        }
        Ok(())
    }

    fn open_handle(
        &self,
        path: &Path,
        desired_access: u32,
        creation_disposition: windows::Win32::Storage::FileSystem::FILE_CREATION_DISPOSITION,
        flags_and_attrs: u32,
        security_descriptor: Option<&[c_void]>,
        is_dir: bool,
        write_through: bool,
    ) -> winfsp::Result<(HANDLE, bool)> {
        let wide = path_to_u16(path)?;
        let sa = security_descriptor.map(|sd| SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.as_ptr() as *mut c_void,
            bInheritHandle: false.into(),
        });
        let sa_ptr = sa.as_ref().map(|s| s as *const SECURITY_ATTRIBUTES);

        let use_overlapped = !is_dir && self.engine.has_flag(FLAG_IOCP_BACKEND);
        let mut final_flags = flags_and_attrs | FILE_FLAG_BACKUP_SEMANTICS.0;
        if use_overlapped {
            final_flags |= FILE_FLAG_OVERLAPPED.0;
        }
        if write_through {
            final_flags |= FILE_FLAG_WRITE_THROUGH.0;
        }

        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                desired_access,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                sa_ptr,
                creation_disposition,
                WIN_FILE_FLAGS(final_flags),
                None,
            )
            .map_err(|_| last_err())?
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(last_err());
        }
        Ok((handle, use_overlapped))
    }

    fn physical_read(
        &self,
        ctx: &PassthroughHandle,
        buf: &mut [u8],
        offset: u64,
    ) -> winfsp::Result<u32> {
        let bytes_read = if ctx.overlapped {
            IocpBackend::read_at(ctx.handle, buf, offset)
                .map_err(|e| win32_to_fsp(WIN32_ERROR(e)))?
        } else {
            let mut ov = OVERLAPPED::default();
            ov.Anonymous.Anonymous.Offset = offset as u32;
            ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
            let mut n = 0u32;
            let res = unsafe { ReadFile(ctx.handle, Some(buf), Some(&mut n), Some(&mut ov)) };
            if res.is_err() {
                let e = unsafe { GetLastError() };
                if e == ERROR_HANDLE_EOF {
                    return Err(FspError::NTSTATUS(STATUS_END_OF_FILE.0));
                }
                return Err(win32_to_fsp(e));
            }
            n
        };

        self.engine
            .telemetry
            .physical_read_ops
            .fetch_add(1, Ordering::Relaxed);
        self.engine
            .telemetry
            .physical_read_bytes
            .fetch_add(bytes_read as u64, Ordering::Relaxed);

        if bytes_read == 0 && !buf.is_empty() {
            return Err(FspError::NTSTATUS(STATUS_END_OF_FILE.0));
        }
        Ok(bytes_read)
    }

    fn physical_write(
        &self,
        ctx: &PassthroughHandle,
        buf: &[u8],
        offset: u64,
    ) -> winfsp::Result<u32> {
        let adaptive_q = self.engine.has_flag(FLAG_ADAPTIVE_QUEUE);
        let _permit = self.engine.queue_ctrl.acquire(adaptive_q);
        let t0 = Instant::now();

        let written = if ctx.overlapped {
            IocpBackend::write_at(ctx.handle, buf, offset)
                .map_err(|e| win32_to_fsp(WIN32_ERROR(e)))?
        } else {
            let mut ov = OVERLAPPED::default();
            ov.Anonymous.Anonymous.Offset = offset as u32;
            ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
            let mut n = 0u32;
            unsafe {
                WriteFile(ctx.handle, Some(buf), Some(&mut n), Some(&mut ov))
                    .map_err(|_| last_err())?;
            }
            n
        };

        let lat_us = t0.elapsed().as_micros() as u64;
        self.engine.queue_ctrl.record_latency_us(lat_us, adaptive_q);
        self.engine
            .telemetry
            .physical_write_ops
            .fetch_add(1, Ordering::Relaxed);
        self.engine
            .telemetry
            .physical_write_bytes
            .fetch_add(written as u64, Ordering::Relaxed);
        Ok(written)
    }

    fn drain_dirty_for_handle(&self, ctx: &PassthroughHandle) -> winfsp::Result<()> {
        if !self.engine.write_coalescer.has_dirty(ctx.file_id) {
            return Ok(());
        }
        let merge = self.engine.has_flag(FLAG_REQUEST_CONSOLIDATION);
        let batches = self.engine.write_coalescer.drain_file(ctx.file_id, merge);
        for (off, data) in batches {
            let _ = self.physical_write(ctx, &data, off)?;
        }
        Ok(())
    }
}

impl FileSystemContext for PassthroughFs {
    type FileContext = PassthroughHandle;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        security_descriptor: Option<&mut [c_void]>,
        _reparse_point_resolver: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> winfsp::Result<FileSecurity> {
        let full = resolve_safe_path(&self.root, file_name)?;
        let wide = path_to_u16(&full)?;
        let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
        if attrs == INVALID_FILE_ATTRIBUTES {
            return Err(last_err());
        }

        let sec_info = (OWNER_SECURITY_INFORMATION
            | GROUP_SECURITY_INFORMATION
            | DACL_SECURITY_INFORMATION)
            .0;
        let mut needed = 0u32;
        if let Some(sd_buf) = security_descriptor {
            let ok = unsafe {
                GetFileSecurityW(
                    PCWSTR(wide.as_ptr()),
                    sec_info,
                    Some(PSECURITY_DESCRIPTOR(sd_buf.as_mut_ptr())),
                    sd_buf.len() as u32,
                    &mut needed,
                )
            };
            if !ok.as_bool() {
                let e = unsafe { GetLastError() };
                if e != ERROR_INSUFFICIENT_BUFFER {
                    return Err(win32_to_fsp(e));
                }
            }
        } else {
            unsafe {
                let _ = GetFileSecurityW(PCWSTR(wide.as_ptr()), sec_info, None, 0, &mut needed);
            }
        }

        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: needed as u64,
            attributes: attrs,
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        granted_access: FileAccessRights,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Self::FileContext> {
        let full = resolve_safe_path(&self.root, file_name)?;
        let wide = path_to_u16(&full)?;
        let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
        let is_dir = attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
        let write_through = (create_options & FILE_WRITE_THROUGH_OPT) != 0;

        let (handle, overlapped) = self.open_handle(
            &full,
            granted_access,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL.0,
            None,
            is_dir,
            write_through,
        )?;
        fill_file_info_from_handle(handle, file_info.as_mut())?;
        let fi = file_info.as_ref();
        Ok(PassthroughHandle {
            handle,
            path: full,
            file_id: fi.index_number,
            is_dir: (fi.file_attributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0,
            overlapped,
            write_through,
            cached_size: AtomicU64::new(fi.file_size),
            dir_buffer: DirBuffer::new(),
            delete_on_close: AtomicBool::new((create_options & FILE_DELETE_ON_CLOSE) != 0),
        })
    }

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        granted_access: FileAccessRights,
        file_attributes: FileFlagsAndAttributes,
        security_descriptor: Option<&[c_void]>,
        allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        _extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Self::FileContext> {
        let full = resolve_safe_path(&self.root, file_name)?;
        let is_dir = (create_options & FILE_DIRECTORY_FILE) != 0;
        let write_through = (create_options & FILE_WRITE_THROUGH_OPT) != 0;

        if allocation_size > 0 {
            self.check_space_for_write(allocation_size)?;
        }

        if is_dir {
            let wide = path_to_u16(&full)?;
            let sa = security_descriptor.map(|sd| SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.as_ptr() as *mut c_void,
                bInheritHandle: false.into(),
            });
            unsafe {
                CreateDirectoryW(
                    PCWSTR(wide.as_ptr()),
                    sa.as_ref().map(|s| s as *const SECURITY_ATTRIBUTES),
                )
                .map_err(|_| last_err())?;
            }
            let (handle, overlapped) = self.open_handle(
                &full,
                granted_access,
                OPEN_EXISTING,
                file_attributes | FILE_ATTRIBUTE_DIRECTORY.0,
                None,
                true,
                false,
            )?;
            fill_file_info_from_handle(handle, file_info.as_mut())?;
            let fi = file_info.as_ref();
            Ok(PassthroughHandle {
                handle,
                path: full,
                file_id: fi.index_number,
                is_dir: true,
                overlapped,
                write_through: false,
                cached_size: AtomicU64::new(0),
                dir_buffer: DirBuffer::new(),
                delete_on_close: AtomicBool::new((create_options & FILE_DELETE_ON_CLOSE) != 0),
            })
        } else {
            let attrs = if file_attributes == 0 {
                FILE_ATTRIBUTE_NORMAL.0
            } else {
                file_attributes
            };
            let (handle, overlapped) = self.open_handle(
                &full,
                granted_access,
                CREATE_NEW,
                attrs,
                security_descriptor,
                false,
                write_through,
            )?;
            if allocation_size > 0 {
                let alloc = FILE_ALLOCATION_INFO {
                    AllocationSize: allocation_size as i64,
                };
                unsafe {
                    let _ = SetFileInformationByHandle(
                        handle,
                        windows::Win32::Storage::FileSystem::FileAllocationInfo,
                        &alloc as *const _ as *const c_void,
                        std::mem::size_of::<FILE_ALLOCATION_INFO>() as u32,
                    );
                }
            }
            fill_file_info_from_handle(handle, file_info.as_mut())?;
            let fi = file_info.as_ref();
            Ok(PassthroughHandle {
                handle,
                path: full,
                file_id: fi.index_number,
                is_dir: false,
                overlapped,
                write_through,
                cached_size: AtomicU64::new(fi.file_size),
                dir_buffer: DirBuffer::new(),
                delete_on_close: AtomicBool::new((create_options & FILE_DELETE_ON_CLOSE) != 0),
            })
        }
    }

    fn close(&self, context: Self::FileContext) {
        if !context.is_dir {
            let _ = self.drain_dirty_for_handle(&context);
            self.engine.read_ahead.remove_file(context.file_id);
        }
        drop(context);
    }

    fn cleanup(&self, context: &Self::FileContext, _file_name: Option<&U16CStr>, flags: u32) {
        let should_delete = (flags & FspCleanupFlags::FspCleanupDelete as u32) != 0
            || context.delete_on_close.load(Ordering::Acquire);
        if should_delete {
            self.engine.cache.invalidate_file(context.file_id);
            self.engine.write_coalescer.discard_file(context.file_id);
            if let Ok(wide) = path_to_u16(&context.path) {
                unsafe {
                    if context.is_dir {
                        let _ = RemoveDirectoryW(PCWSTR(wide.as_ptr()));
                    } else {
                        let _ = DeleteFileW(PCWSTR(wide.as_ptr()));
                    }
                }
            }
        } else if !context.is_dir {
            let _ = self.drain_dirty_for_handle(context);
        }
    }

    fn flush(
        &self,
        context: Option<&Self::FileContext>,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        self.engine
            .telemetry
            .flush_ops
            .fetch_add(1, Ordering::Relaxed);
        if let Some(ctx) = context {
            if !ctx.is_dir {
                // Durability guarantee: drain ALL coalesced writes before FlushFileBuffers
                self.drain_dirty_for_handle(ctx)?;
                unsafe {
                    FlushFileBuffers(ctx.handle).map_err(|_| last_err())?;
                }
                if let Some(ref wal) = self.engine.wal {
                    let _ = wal.append(WalOp::Checkpoint, ctx.file_id, &[], false);
                }
            }
            fill_file_info_from_handle(ctx.handle, file_info)?;
        }
        Ok(())
    }

    fn get_file_info(
        &self,
        context: &Self::FileContext,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        fill_file_info_from_handle(context.handle, file_info)?;
        let cached = context.cached_size.load(Ordering::Relaxed);
        if cached > file_info.file_size {
            file_info.file_size = cached;
            file_info.allocation_size = (cached + 4095) & !4095;
        }
        Ok(())
    }

    fn get_security(
        &self,
        context: &Self::FileContext,
        security_descriptor: Option<&mut [c_void]>,
    ) -> winfsp::Result<u64> {
        let sec_info = (OWNER_SECURITY_INFORMATION
            | GROUP_SECURITY_INFORMATION
            | DACL_SECURITY_INFORMATION)
            .0;
        let mut needed = 0u32;
        if let Some(sd_buf) = security_descriptor {
            unsafe {
                if GetKernelObjectSecurity(
                    context.handle,
                    sec_info,
                    Some(PSECURITY_DESCRIPTOR(sd_buf.as_mut_ptr())),
                    sd_buf.len() as u32,
                    &mut needed,
                )
                .is_err()
                {
                    let e = GetLastError();
                    if e != ERROR_INSUFFICIENT_BUFFER {
                        return Err(win32_to_fsp(e));
                    }
                }
            }
        } else {
            unsafe {
                let _ = GetKernelObjectSecurity(context.handle, sec_info, None, 0, &mut needed);
            }
        }
        Ok(needed as u64)
    }

    fn set_security(
        &self,
        context: &Self::FileContext,
        security_information: u32,
        modification_descriptor: ModificationDescriptor,
    ) -> winfsp::Result<()> {
        unsafe {
            SetKernelObjectSecurity(
                context.handle,
                windows::Win32::Security::OBJECT_SECURITY_INFORMATION(security_information),
                PSECURITY_DESCRIPTOR(modification_descriptor.as_mut_ptr()),
            )
            .map_err(|_| last_err())
        }
    }

    fn overwrite(
        &self,
        context: &Self::FileContext,
        file_attributes: FileFlagsAndAttributes,
        replace_file_attributes: bool,
        allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        self.engine.cache.invalidate_file(context.file_id);
        self.engine.write_coalescer.discard_file(context.file_id);
        context.cached_size.store(0, Ordering::Release);

        let eof = FILE_END_OF_FILE_INFO { EndOfFile: 0 };
        unsafe {
            SetFileInformationByHandle(
                context.handle,
                windows::Win32::Storage::FileSystem::FileEndOfFileInfo,
                &eof as *const _ as *const c_void,
                std::mem::size_of::<FILE_END_OF_FILE_INFO>() as u32,
            )
            .map_err(|_| last_err())?;
        }
        if allocation_size > 0 {
            self.check_space_for_write(allocation_size)?;
            let alloc = FILE_ALLOCATION_INFO {
                AllocationSize: allocation_size as i64,
            };
            unsafe {
                let _ = SetFileInformationByHandle(
                    context.handle,
                    windows::Win32::Storage::FileSystem::FileAllocationInfo,
                    &alloc as *const _ as *const c_void,
                    std::mem::size_of::<FILE_ALLOCATION_INFO>() as u32,
                );
            }
        }
        if replace_file_attributes && file_attributes != 0 {
            let basic = FILE_BASIC_INFO {
                FileAttributes: file_attributes,
                ..Default::default()
            };
            unsafe {
                let _ = SetFileInformationByHandle(
                    context.handle,
                    windows::Win32::Storage::FileSystem::FileBasicInfo,
                    &basic as *const _ as *const c_void,
                    std::mem::size_of::<FILE_BASIC_INFO>() as u32,
                );
            }
        }
        fill_file_info_from_handle(context.handle, file_info)
    }

    fn set_basic_info(
        &self,
        context: &Self::FileContext,
        file_attributes: u32,
        creation_time: u64,
        last_access_time: u64,
        last_write_time: u64,
        last_change_time: u64,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let basic = FILE_BASIC_INFO {
            CreationTime: creation_time as i64,
            LastAccessTime: last_access_time as i64,
            LastWriteTime: last_write_time as i64,
            ChangeTime: last_change_time as i64,
            FileAttributes: if file_attributes == INVALID_FILE_ATTRIBUTES {
                0
            } else {
                file_attributes
            },
        };
        unsafe {
            SetFileInformationByHandle(
                context.handle,
                windows::Win32::Storage::FileSystem::FileBasicInfo,
                &basic as *const _ as *const c_void,
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
            .map_err(|_| last_err())?;
        }
        fill_file_info_from_handle(context.handle, file_info)
    }

    fn set_file_size(
        &self,
        context: &Self::FileContext,
        new_size: u64,
        set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        self.drain_dirty_for_handle(context)?;
        self.engine.cache.invalidate_file(context.file_id);

        if set_allocation_size {
            let alloc = FILE_ALLOCATION_INFO {
                AllocationSize: new_size as i64,
            };
            unsafe {
                SetFileInformationByHandle(
                    context.handle,
                    windows::Win32::Storage::FileSystem::FileAllocationInfo,
                    &alloc as *const _ as *const c_void,
                    std::mem::size_of::<FILE_ALLOCATION_INFO>() as u32,
                )
                .map_err(|_| last_err())?;
            }
        } else {
            let eof = FILE_END_OF_FILE_INFO {
                EndOfFile: new_size as i64,
            };
            unsafe {
                SetFileInformationByHandle(
                    context.handle,
                    windows::Win32::Storage::FileSystem::FileEndOfFileInfo,
                    &eof as *const _ as *const c_void,
                    std::mem::size_of::<FILE_END_OF_FILE_INFO>() as u32,
                )
                .map_err(|_| last_err())?;
            }
            context.cached_size.store(new_size, Ordering::Release);
        }
        fill_file_info_from_handle(context.handle, file_info)
    }

    fn rename(
        &self,
        context: &Self::FileContext,
        file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> winfsp::Result<()> {
        let _ = self.drain_dirty_for_handle(context);
        self.engine.cache.invalidate_file(context.file_id);

        let src = resolve_safe_path(&self.root, file_name)?;
        let dst = resolve_safe_path(&self.root, new_file_name)?;
        let src_w = path_to_u16(&src)?;
        let dst_w = path_to_u16(&dst)?;
        let flags = if replace_if_exists {
            MOVEFILE_REPLACE_EXISTING
        } else {
            windows::Win32::Storage::FileSystem::MOVE_FILE_FLAGS(0)
        };
        unsafe {
            MoveFileExW(PCWSTR(src_w.as_ptr()), PCWSTR(dst_w.as_ptr()), flags)
                .map_err(|_| last_err())
        }
    }

    fn set_delete(
        &self,
        context: &Self::FileContext,
        _file_name: &U16CStr,
        delete_file: bool,
    ) -> winfsp::Result<()> {
        let disp = FILE_DISPOSITION_INFO {
            DeleteFile: delete_file,
        };
        unsafe {
            SetFileInformationByHandle(
                context.handle,
                windows::Win32::Storage::FileSystem::FileDispositionInfo,
                &disp as *const _ as *const c_void,
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
            .map_err(|_| last_err())?;
        }
        context.delete_on_close.store(delete_file, Ordering::Release);
        Ok(())
    }

    fn read(
        &self,
        context: &Self::FileContext,
        buffer: &mut [u8],
        offset: u64,
    ) -> winfsp::Result<u32> {
        let t0 = Instant::now();
        let bs = self.engine.block_size as u64;
        let block_idx = offset / bs;

        // 1. Read-your-own-writes from dirty coalescing buffer (lock-free when clean)
        if self
            .engine
            .write_coalescer
            .read_exact(context.file_id, offset, buffer)
        {
            let n = buffer.len() as u32;
            self.engine
                .telemetry
                .logical_read_ops
                .fetch_add(1, Ordering::Relaxed);
            self.engine
                .telemetry
                .logical_read_bytes
                .fetch_add(n as u64, Ordering::Relaxed);
            if let Some(d) = self.engine.policy.observe_read(block_idx, n as u64, true) {
                self.engine.apply_policy_if_enabled(d);
            }
            return Ok(n);
        }

        // Flush dirty writes only if this read range actually overlaps staged dirty bytes
        if self
            .engine
            .write_coalescer
            .overlaps_dirty(context.file_id, offset, buffer.len())
        {
            self.drain_dirty_for_handle(context)?;
        }

        let flags = self.engine.fast_flags.load(Ordering::Relaxed);
        let enable_read_cache = (flags & FLAG_READ_CACHE) != 0;
        let enable_inflight_dedup = (flags & FLAG_INFLIGHT_DEDUP) != 0;
        let enable_buffer_pool = (flags & FLAG_BUFFER_POOL) != 0;
        let enable_read_ahead = (flags & FLAG_READ_AHEAD) != 0;
        let is_single_block = offset % bs == 0 && buffer.len() == bs as usize;

        let (bytes_read, was_hit) = if enable_read_cache
            && is_single_block
            && !self.engine.cache.is_bypassed()
        {
            let key = BlockKey {
                file_id: context.file_id,
                block_idx,
            };
            if let Some(cached) = self.engine.cache.get(key) {
                let copy_len = cached.len().min(buffer.len());
                buffer[..copy_len].copy_from_slice(&cached[..copy_len]);
                (copy_len as u32, true)
            } else {
                // Cache miss: optional in-flight read deduplication
                let loaded = if enable_inflight_dedup {
                    self.engine
                        .dedup
                        .get_or_load(key, || {
                            let mut tmp = if enable_buffer_pool {
                                self.engine.buffer_pool.acquire(bs as usize)
                            } else {
                                vec![0u8; bs as usize]
                            };
                            let n = self.physical_read(context, &mut tmp, offset).map_err(|e| {
                                match e {
                                    FspError::NTSTATUS(s) => s,
                                    _ => STATUS_UNSUCCESSFUL.0,
                                }
                            })?;
                            let arc: Arc<[u8]> = tmp[..n as usize].into();
                            if enable_buffer_pool {
                                self.engine.buffer_pool.release(tmp);
                            }
                            Ok(arc)
                        })
                        .map_err(FspError::NTSTATUS)?
                } else {
                    let mut tmp = vec![0u8; bs as usize];
                    let n = self.physical_read(context, &mut tmp, offset)?;
                    tmp[..n as usize].into()
                };

                let copy_len = loaded.len().min(buffer.len());
                buffer[..copy_len].copy_from_slice(&loaded[..copy_len]);
                self.engine.cache.put(key, loaded);
                let _ = enable_read_ahead;
                (copy_len as u32, false)
            }
        } else {
            let n = self.physical_read(context, buffer, offset)?;
            (n, false)
        };

        let lat_us = t0.elapsed().as_micros() as u64;
        self.engine
            .telemetry
            .logical_read_ops
            .fetch_add(1, Ordering::Relaxed);
        self.engine
            .telemetry
            .logical_read_bytes
            .fetch_add(bytes_read as u64, Ordering::Relaxed);
        self.engine
            .telemetry
            .total_latency_us
            .fetch_add(lat_us, Ordering::Relaxed);
        self.engine
            .telemetry
            .latency_samples
            .fetch_add(1, Ordering::Relaxed);

        if let Some(d) = self
            .engine
            .policy
            .observe_read(block_idx, bytes_read as u64, was_hit)
        {
            self.engine.apply_policy_if_enabled(d);
        }

        Ok(bytes_read)
    }

    fn write(
        &self,
        context: &Self::FileContext,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<u32> {
        let t0 = Instant::now();
        let mut actual_offset = offset;
        let mut write_slice = buffer;

        let cur_size = context.cached_size.load(Ordering::Relaxed);
        if write_to_eof {
            actual_offset = cur_size;
        } else if constrained_io {
            if actual_offset >= cur_size {
                file_info.file_size = cur_size;
                file_info.allocation_size = (cur_size + 4095) & !4095;
                return Ok(0);
            }
            let max_len = (cur_size - actual_offset) as usize;
            if write_slice.len() > max_len {
                write_slice = &write_slice[..max_len];
            }
        }

        if !write_slice.is_empty() && actual_offset % (4 * 1024 * 1024) < write_slice.len() as u64 {
            self.check_space_for_write(write_slice.len() as u64)?;
        }

        // Keep read cache strictly coherent with writes
        self.engine
            .cache
            .invalidate_range(context.file_id, actual_offset, write_slice.len());

        let can_coalesce = self.engine.has_flag(FLAG_WRITE_COALESCING)
            && !context.write_through
            && !write_slice.is_empty()
            && write_slice.len() <= 64 * 1024;

        let bytes_written = if can_coalesce {
            let need_flush =
                self.engine
                    .write_coalescer
                    .stage_write(context.file_id, actual_offset, write_slice);
            if need_flush {
                self.drain_dirty_for_handle(context)?;
            }
            write_slice.len() as u32
        } else {
            self.drain_dirty_for_handle(context)?;
            self.physical_write(context, write_slice, actual_offset)?
        };

        let new_end = actual_offset + bytes_written as u64;
        let new_size = context
            .cached_size
            .fetch_max(new_end, Ordering::AcqRel)
            .max(new_end);

        // Fast-path FileInfo update (eliminates per-write GetFileInformationByHandle syscall)
        file_info.file_attributes = FILE_ATTRIBUTE_NORMAL.0;
        file_info.file_size = new_size;
        file_info.allocation_size = (new_size + 4095) & !4095;
        file_info.index_number = context.file_id;

        let lat_us = t0.elapsed().as_micros() as u64;
        self.engine
            .telemetry
            .logical_write_ops
            .fetch_add(1, Ordering::Relaxed);
        self.engine
            .telemetry
            .logical_write_bytes
            .fetch_add(bytes_written as u64, Ordering::Relaxed);
        self.engine
            .telemetry
            .total_latency_us
            .fetch_add(lat_us, Ordering::Relaxed);
        self.engine
            .telemetry
            .latency_samples
            .fetch_add(1, Ordering::Relaxed);

        if let Some(d) = self
            .engine
            .policy
            .observe_write(bytes_written as u64, context.write_through)
        {
            self.engine.apply_policy_if_enabled(d);
        }

        Ok(bytes_written)
    }

    fn read_directory(
        &self,
        context: &Self::FileContext,
        pattern: Option<&U16CStr>,
        marker: DirMarker,
        buffer: &mut [u8],
    ) -> winfsp::Result<u32> {
        if let Ok(lock) = context.dir_buffer.acquire(marker.is_none(), None) {
            let pat = pattern
                .map(|p| p.to_string_lossy())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "*".to_string());
            let search_path = context.path.join(pat);
            let wide = path_to_u16(&search_path)?;

            let mut find_data = WIN32_FIND_DATAW::default();
            let find_handle = unsafe { FindFirstFileW(PCWSTR(wide.as_ptr()), &mut find_data) };
            if let Ok(fh) = find_handle {
                if fh != INVALID_HANDLE_VALUE {
                    loop {
                        let name_len = find_data
                            .cFileName
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(find_data.cFileName.len());
                        let name_slice = &find_data.cFileName[..name_len];

                        // Hide internal WAL file from mounted virtual volume
                        if name_slice != [
                            b'.' as u16, b'r' as u16, b'u' as u16, b's' as u16, b't' as u16,
                            b'd' as u16, b'r' as u16, b'i' as u16, b'v' as u16, b'e' as u16,
                            b'_' as u16, b'w' as u16, b'a' as u16, b'l' as u16, b'.' as u16,
                            b'l' as u16, b'o' as u16, b'g' as u16,
                        ] {
                            let mut dir_info = DirInfo::<255>::new();
                            let fi = dir_info.file_info_mut();
                            fi.file_attributes = find_data.dwFileAttributes;
                            fi.file_size = ((find_data.nFileSizeHigh as u64) << 32)
                                | (find_data.nFileSizeLow as u64);
                            fi.allocation_size = (fi.file_size + 4095) & !4095;
                            fi.creation_time = ft_to_u64(find_data.ftCreationTime);
                            fi.last_access_time = ft_to_u64(find_data.ftLastAccessTime);
                            fi.last_write_time = ft_to_u64(find_data.ftLastWriteTime);
                            fi.change_time = fi.last_write_time;

                            if dir_info.set_name_raw(name_slice).is_ok()
                                && lock.write(&mut dir_info).is_err()
                            {
                                break;
                            }
                        }

                        if unsafe { FindNextFileW(fh, &mut find_data) }.is_err() {
                            break;
                        }
                    }
                    unsafe {
                        let _ = FindClose(fh);
                    }
                }
            }
            drop(lock);
        }

        Ok(context.dir_buffer.read(marker, buffer))
    }

    fn get_volume_info(&self, out_volume_info: &mut VolumeInfo) -> winfsp::Result<()> {
        let (total, free_avail) = self.query_disk_space()?;
        out_volume_info.total_size = total;
        out_volume_info.free_size = free_avail.saturating_sub(self.min_free_bytes);
        out_volume_info.set_volume_label("RustDrive");
        Ok(())
    }
}
