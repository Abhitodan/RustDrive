use rand::Rng;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use rustdrive_core::embedded::AlignedBuf;
use rustdrive_core::iocp::IocpBackend;
use rustdrive_core::ioring::Win11IoRing;
use rustdrive_core::singularity::SingularityEngine;
use std::os::windows::ffi::OsStrExt;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING, ReadFile,
};
use windows::Win32::System::IO::OVERLAPPED;
use windows::core::PCWSTR;

fn open_buffered(path: &std::path::Path) -> HANDLE {
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .unwrap()
    }
}

fn buffered_read(h: HANDLE, buf: &mut [u8], off: u64) {
    let mut ov = OVERLAPPED::default();
    ov.Anonymous.Anonymous.Offset = off as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (off >> 32) as u32;
    let mut n = 0u32;
    unsafe {
        let _ = ReadFile(h, Some(buf), Some(&mut n), Some(&mut ov));
    }
}

/// Generates realistic ~2.5x-3.0x compressible structured JSON/log data (unique IDs + random values,
/// NOT fake 32:1 repeating strings).
fn make_realistic_compressible_128k(seed: u64) -> AlignedBuf {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut ab = AlignedBuf::new(128 * 1024);
    let mut out = Vec::with_capacity(128 * 1024);
    let mut seq = seed * 10_000;
    while out.len() < 128 * 1024 {
        let lat: u32 = rng.random_range(12..9850);
        let uid: u64 = rng.random();
        let line = format!(
            "{{\"ts\":1766260{:06},\"seq\":{},\"uid\":\"{:016x}\",\"op\":\"read\",\"lat_us\":{},\"ok\":true}}\n",
            seq % 999_999,
            seq,
            uid,
            lat
        );
        out.extend_from_slice(line.as_bytes());
        seq += 1;
    }
    ab.as_mut_slice().copy_from_slice(&out[..128 * 1024]);
    ab
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let data_path = std::path::PathBuf::from(r"c:\Abhitodan\RustDrive\honest_dev_bench.dat");
    let _ = std::fs::remove_file(&data_path);
    let file_mb = 256usize;
    let file_bytes = file_mb * 1024 * 1024;

    let eng = Arc::new(SingularityEngine::open(&data_path, None, 128, 32)?);
    {
        let mut ring = Win11IoRing::new(64)?;
        let mut chunk = AlignedBuf::new(1024 * 1024);
        let mut rng = ChaCha8Rng::seed_from_u64(7);
        rng.fill(chunk.as_mut_slice());
        for mb in 0..file_mb {
            let ops = [((mb * 1024 * 1024) as u64, chunk.as_slice())];
            ring.write_batch(eng.raw_handle(), &ops)?;
        }
    }
    let buf_handle = open_buffered(&data_path);

    println!("=================================================================================");
    println!("  ZERO-MANIPULATION REAL-DEVELOPER BENCHMARK (KIOXIA BG6 1024GB, Win11 26300)");
    println!("  Comparing: Windows Buffered (Cc) vs. Win32 Direct vs. RustDrive Singularity");
    println!("=================================================================================\n");

    // 1. APPLES-TO-APPLES WARM 4K READ (1T): Windows Cache Manager (RAM) vs. Singularity S3-FIFO (RAM)
    {
        let hot_blocks = 4096u64; // 16 MiB
        let ops = 200_000usize;
        let mut b = [0u8; 4096];
        // Pre-warm Windows Cache Manager
        for i in 0..hot_blocks {
            buffered_read(buf_handle, &mut b, i * 4096);
        }
        let mut rng = ChaCha8Rng::seed_from_u64(42);
        let t0 = Instant::now();
        for _ in 0..ops {
            let blk = rng.random_range(0..hot_blocks);
            buffered_read(buf_handle, &mut b, blk * 4096);
        }
        let cc_mb_s = (ops as f64 * 4096.0 / 1048576.0) / t0.elapsed().as_secs_f64();

        // Pre-warm Singularity S3-FIFO
        let mut ring = Win11IoRing::new(32)?;
        let mut ab = AlignedBuf::new(4096);
        for i in 0..hot_blocks {
            let _ = eng.read_page(&mut ring, i * 4096, 4096, &mut ab)?;
        }
        let mut rng2 = ChaCha8Rng::seed_from_u64(42);
        let t1 = Instant::now();
        for _ in 0..ops {
            let blk = rng2.random_range(0..hot_blocks);
            let _ = eng.read_page(&mut ring, blk * 4096, 4096, &mut ab)?;
        }
        let sing_mb_s = (ops as f64 * 4096.0 / 1048576.0) / t1.elapsed().as_secs_f64();

        println!("[1] WARM 4K RANDOM READ (1T, 16 MiB in RAM — APPLES-TO-APPLES)");
        println!("  Windows Cache Manager (Buffered ReadFile): {:>9.1} MB/s (syscall per read)", cc_mb_s);
        println!("  RustDrive Singularity (In-Proc S3-FIFO)  : {:>9.1} MB/s ({:.1}x faster, zero syscall)\n",
            sing_mb_s, sing_mb_s / cc_mb_s);
    }

    // 2. COLD 128K DIRECT NVME STREAMING (4T): Win32 Direct vs. Win11 IORing
    {
        let threads = 4usize;
        let batch_sz = 16usize;
        let batches = 200usize;
        let total_128k = (file_bytes / 131072) as u64;

        let t0 = Instant::now();
        let mut hs = Vec::new();
        for tid in 0..threads {
            let h = eng.raw_handle().0 as usize;
            hs.push(std::thread::spawn(move || {
                let handle = HANDLE(h as *mut _);
                let mut ab = AlignedBuf::new(131072);
                let mut pos = (tid as u64 * 128) % total_128k;
                for _ in 0..(batches * batch_sz) {
                    let _ = IocpBackend::read_at(handle, ab.as_mut_slice(), (pos % total_128k) * 131072);
                    pos += 1;
                }
            }));
        }
        for h in hs { h.join().unwrap(); }
        let direct_mb_s = (threads * batches * batch_sz * 128) as f64 / 1024.0 / t0.elapsed().as_secs_f64();

        let t1 = Instant::now();
        let mut hs = Vec::new();
        for tid in 0..threads {
            let e = Arc::clone(&eng);
            hs.push(std::thread::spawn(move || {
                let mut ring = Win11IoRing::new(32).unwrap();
                let mut bufs: Vec<AlignedBuf> = (0..batch_sz).map(|_| AlignedBuf::new(131072)).collect();
                let mut pos = (tid as u64 * 128) % total_128k;
                for _ in 0..batches {
                    let mut reqs: Vec<(u64, &mut [u8])> = bufs.iter_mut().map(|ab| {
                        let off = (pos % total_128k) * 131072;
                        pos += 1;
                        (off, ab.as_mut_slice())
                    }).collect();
                    e.stream_batch(&mut ring, &mut reqs).unwrap();
                }
            }));
        }
        for h in hs { h.join().unwrap(); }
        let ioring_mb_s = (threads * batches * batch_sz * 128) as f64 / 1024.0 / t1.elapsed().as_secs_f64();

        println!("[2] COLD 128K DIRECT NVME STREAMING (4T, 100% MISS)");
        println!("  Win32 Direct ReadFile (4T) : {:>9.1} MB/s", direct_mb_s);
        println!("  Singularity Win11 IORing   : {:>9.1} MB/s ({:.2}x speedup)\n", ioring_mb_s, ioring_mb_s / direct_mb_s);
    }

    // 3. REALISTIC ~2.5x COMPRESSIBLE 128K WRITES (Unique JSON logs, NOT 32:1 repeating!)
    {
        let mut ring = Win11IoRing::new(64)?;
        let realistic_buf = make_realistic_compressible_128k(2026);
        let actual_ratio = 131072.0 / lz4_flex::compress(realistic_buf.as_slice()).len() as f64;
        let n = 1024usize; // 128 MiB

        let t0 = Instant::now();
        for k in 0..n {
            let _ = IocpBackend::write_at(eng.raw_handle(), realistic_buf.as_slice(), ((k % 1024) * 131072) as u64);
        }
        let std_mb_s = 128.0 / t0.elapsed().as_secs_f64();

        let p0 = eng.phys_write_bytes.load(Ordering::Relaxed);
        let t1 = Instant::now();
        for k in 0..n {
            let _ = eng.write_large_extent_adaptive(&mut ring, ((k % 1024) * 131072) as u64, &realistic_buf, 131072)?;
        }
        let sing_mb_s = 128.0 / t1.elapsed().as_secs_f64();
        let phys_mb = (eng.phys_write_bytes.load(Ordering::Relaxed) - p0) as f64 / 1048576.0;

        println!("[3] REALISTIC STRUCTURED JSON WRITES (128 MiB, Actual LZ4 Ratio = {:.2}:1)", actual_ratio);
        println!("  Win32 Direct WriteFile     : {:>9.1} MB/s (128.0 MiB phys)", std_mb_s);
        println!("  Singularity Entropy-LZ4    : {:>9.1} MB/s ({:.1} MiB phys, {:.2}x speed, {:.0}% wear saved)\n",
            sing_mb_s, phys_mb, sing_mb_s / std_mb_s, (1.0 - phys_mb / 128.0) * 100.0);
    }

    unsafe { let _ = CloseHandle(buf_handle); }
    drop(eng);
    let _ = std::fs::remove_file(&data_path);
    Ok(())
}
