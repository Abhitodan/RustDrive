mod api;
mod passthrough;
mod path_guard;

use clap::Parser;
use passthrough::PassthroughFs;
use rustdrive_core::RustDriveEngine;
use rustdrive_core::config::EngineConfig;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use winfsp::host::{FileSystemHost, VolumeParams};

#[derive(Parser, Debug)]
#[command(name = "rustdrive-fs", about = "RustDrive Workload-Adaptive NVMe Virtual Filesystem")]
struct Args {
    /// Mount point drive letter (e.g. X: or R:)
    #[arg(long, default_value = "X:")]
    mount: String,
    /// Dedicated backing directory on NVMe SSD
    #[arg(long, default_value = r"c:\Abhitodan\RustDrive\backing_store")]
    backing: PathBuf,
    /// Run in pure unoptimized passthrough mode (disables all optimization modules)
    #[arg(long, default_value_t = false)]
    passthrough: bool,
    /// Read cache RAM budget in MiB
    #[arg(long, default_value_t = 128)]
    cache_mb: usize,
    /// Dirty write-coalescing RAM budget in MiB
    #[arg(long, default_value_t = 32)]
    dirty_mb: usize,
    /// Minimum free space reserve on backing drive in MiB
    #[arg(long, default_value_t = 512)]
    min_free_mb: u64,
    /// WinFsp dispatcher worker threads (0 = WinFsp default)
    #[arg(long, default_value_t = 0)]
    threads: u32,
    /// WinFsp kernel FileInfo cache timeout in ms
    #[arg(long, default_value_t = 1000)]
    file_info_timeout: u32,
    /// Local HTTP/JSON telemetry & control API port (0 = disabled)
    #[arg(long, default_value_t = 7878)]
    api_port: u16,
    /// UI assets directory (for Phase 8 management interface)
    #[arg(long, default_value = r"c:\Abhitodan\RustDrive\ui")]
    ui_dir: PathBuf,
    /// Benchmarks results directory
    #[arg(long, default_value = r"c:\Abhitodan\RustDrive\benchmarks")]
    bench_dir: PathBuf,
}

fn preload_winfsp_dll() {
    use windows::Win32::System::LibraryLoader::SetDllDirectoryW;
    use windows::core::w;
    unsafe {
        let _ = SetDllDirectoryW(w!(r"C:\Program Files (x86)\WinFsp\bin"));
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    preload_winfsp_dll();
    let _init = winfsp::winfsp_init_or_die();

    let mut cfg = if args.passthrough {
        EngineConfig::passthrough()
    } else {
        EngineConfig::default()
    };
    cfg.cache_budget_mb = args.cache_mb;
    cfg.dirty_budget_mb = args.dirty_mb;

    std::fs::create_dir_all(&args.backing)?;
    let engine = Arc::new(RustDriveEngine::new(
        cfg.clone(),
        &args.mount,
        &args.backing,
    )?);

    let fs = PassthroughFs::new(
        args.backing.clone(),
        args.min_free_mb * 1024 * 1024,
        Arc::clone(&engine),
    )?;

    let mut params = VolumeParams::new();
    params
        .sector_size(512)
        .sectors_per_allocation_unit(8)
        .max_component_length(255)
        .volume_serial_number(0x5244_5256)
        .filesystem_name("RustDrive")
        .case_preserved_names(true)
        .unicode_on_disk(true)
        .persistent_acls(true)
        .post_cleanup_when_modified_only(true)
        .flush_and_purge_on_cleanup(false)
        .irp_capacity(1024)
        .file_info_timeout(args.file_info_timeout);

    let mut host = FileSystemHost::new(params, fs)?;
    host.mount(&args.mount)?;
    host.start_with_threads(args.threads)?;

    let running = Arc::new(AtomicBool::new(true));
    let _api_handle = if args.api_port > 0 {
        match api::spawn_control_server(
            Arc::clone(&engine),
            args.api_port,
            Arc::clone(&running),
            args.ui_dir.clone(),
            args.bench_dir.clone(),
        ) {
            Ok(h) => {
                println!(
                    "[RustDrive] Telemetry/Control API listening on http://127.0.0.1:{}",
                    args.api_port
                );
                Some(h)
            }
            Err(e) => {
                eprintln!("[RustDrive] Warning: API bind failed: {e}");
                None
            }
        }
    } else {
        None
    };

    println!(
        "[RustDrive] Mounted {} -> {} (mode={}, cache={} MiB, dirty={} MiB, iocp={}, adaptive={})",
        args.mount,
        args.backing.display(),
        if args.passthrough {
            "passthrough"
        } else {
            "optimized"
        },
        cfg.cache_budget_mb,
        cfg.dirty_budget_mb,
        cfg.enable_iocp_backend,
        cfg.enable_adaptive_policy
    );

    let r = running.clone();
    ctrlc::set_handler(move || {
        r.store(false, Ordering::SeqCst);
    })?;

    while running.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(100));
    }

    println!("[RustDrive] Unmounting {} gracefully...", args.mount);
    host.stop();
    host.unmount();
    if let Some(ref wal) = engine.wal {
        let _ = wal.checkpoint_and_truncate();
    }
    println!("[RustDrive] Unmounted cleanly.");
    Ok(())
}
