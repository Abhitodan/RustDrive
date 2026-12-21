<p align="center">
  <img src="docs/assets/hero-banner.jpg" alt="RustDrive: High-Performance Windows 11 NVMe Storage Engine, S3-FIFO Cache, Windows IORing v3, and WinFsp Virtual Filesystem in Rust" width="100%" />
</p>

<div align="center">

# RustDrive

**Workload-Adaptive Windows 11 NVMe Storage Engine, S3-FIFO In-Memory Cache, and WinFsp Virtual Filesystem in Rust**

[![Rust](https://img.shields.io/badge/Rust-1.100_Stable-1B2430?style=flat-square)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/OS-Windows_11_x64-2F6292?style=flat-square)](https://www.microsoft.com/windows)
[![Windows IORing](https://img.shields.io/badge/Async_IO-Win11_IORing_v3-E06A3B?style=flat-square)](crates/rustdrive-core/src/ioring.rs)
[![Cache](https://img.shields.io/badge/Cache-64_Shard_S3--FIFO-244C73?style=flat-square)](crates/rustdrive-core/src/cache.rs)
[![Durability](https://img.shields.io/badge/Integrity-CRC32C_WAL_Verified-2EA067?style=flat-square)](benchmarks/integrity_suite.ps1)
[![Driverless](https://img.shields.io/badge/Embedded_Mode-Zero_Kernel_Driver-374151?style=flat-square)](#mode-comparison)

[Overview](#overview) · [Architecture](#architecture) · [Benchmarks](#bare-metal-benchmarks) · [Real-World Use Cases](#real-world-use-cases) · [Trade-Offs](#measured-limits-and-trade-offs) · [Quick Start](#quick-start) · [FAQ](#engineering-faq)

</div>

---

## Overview

**RustDrive** is a high-performance **Windows 11 NVMe storage engine** and **virtual filesystem** written in Rust. It brings Linux `io_uring`-class batched asynchronous file I/O to Windows 11 via native **Windows IORing (`CreateIoRing`, `IORING_VERSION_3`)**, pairs it with a lock-sharded **S3-FIFO** scan-resistant cache, and protects SSD endurance with write combining, compressibility-gated LZ4, and a crash-safe **CRC32C Write-Ahead Log (WAL)**.

Standard Win32 file APIs issue one system call per read or write. On PCIe Gen4 and Gen5 NVMe drives, that syscall overhead limits cold throughput and wastes CPU cycles. Meanwhile, uncoalesced random writes accelerate flash wear and trigger TLC latency spikes once a drive passes 90% capacity. RustDrive addresses both bottlenecks with zero kernel drivers required for embedded use.

<a id="mode-comparison"></a>

| Capability | Embedded Mode (`rustdrive-core`) | Virtual Drive Mode (`rustdrive-fs`) |
|---|---|---|
| **How apps connect** | Direct in-process Rust library | Standard Windows drive letter (`X:\` or `R:\`) via WinFsp |
| **Kernel driver needed** | None (pure Windows 11 user-mode `IORing` v3) | WinFsp runtime (`WinFsp.sys`) |
| **Cold NVMe read speed** | **5,347 MB/s** (`1.29x` over Win32 Direct) | `1,083 MB/s` sequential / `421 MB/s` cold 4K |
| **Warm repeat read speed** | **8,579 MB/s** (1T, `13.8x` vs Windows Cache Mgr) | `159 MB/s` mixed (`-64.6%` physical SSD traffic) |
| **Best suited for** | AI/ML loaders, embedded DBs, SQLite VFS, game engines | Accelerating iSCSI, NAS/SMB, external HDDs, wear reduction |

<details>
<summary><strong>Interactive Decision Guide: Which RustDrive mode fits your project?</strong></summary>
<br>

- **Choose `rustdrive-core` (Embedded)** if you control the application code and want to beat native Windows NTFS directly on a local PCIe Gen4/Gen5 NVMe SSD with zero driver installation.
- **Choose `rustdrive-fs` (Virtual Drive `X:\` / `R:\`)** if you want unmodified Windows apps to get RAM caching, live telemetry, and wear reduction in front of slower backing storage (iSCSI, SMB/NAS, cloud mounts, or spinning disks).
- **Do not use either write-coalescing layer** in front of synchronous database transaction logs (such as SQL Server `.ldf` files), where every commit must wait on `FlushFileBuffers`.

</details>

---

## Architecture

<p align="center">
  <img src="docs/assets/architecture-flow.jpg" alt="RustDrive Data Path: 64-Shard S3-FIFO RAM Cache, Windows 11 IORing Batching, 16-Shard Write Combiner, CRC32C WAL, and PCIe Gen4 NVMe" width="100%" />
</p>

```mermaid
flowchart LR
    A["Application / DB / Loader"] --> B{"64-Shard O(1) S3-FIFO\nRAM Cache"}
    B -- "Hit (~200 ns)" --> C["Zero-Syscall Return\n8,579 MB/s (1T)"]
    B -- "Miss (Cold)" --> D["Win11 IORing v3\nBatched SubmitIoRing"]
    D --> E["PCIe Gen4 NVMe\n5,347 MB/s Cold"]
    A -- "Writes" --> F["16-Shard Write Combiner\n+ 4 KB Entropy LZ4 Gate"]
    F --> G["CRC32C WAL + FlushFileBuffers\n59-74% Less SSD Wear"]
    G --> E
```

<details>
<summary><strong>Inspect Rust Embedded API Example (crates/rustdrive-core)</strong></summary>

```rust
use rustdrive_core::embedded::AlignedBuf;
use rustdrive_core::ioring::Win11IoRing;
use rustdrive_core::singularity::SingularityEngine;

fn main() -> std::io::Result<()> {
    // 128 MiB 64-shard S3-FIFO read cache, 32 MiB 16-shard write coalescer, CRC32C WAL
    let engine = SingularityEngine::open("data.bin", Some("wal.log".as_ref()), 128, 32)?;
    let mut ring = Win11IoRing::new(64)?;
    let mut page = AlignedBuf::new(8192);

    // 1. Read 8 KB page (checks S3-FIFO RAM first, falls back to direct Win11 IORing)
    let _was_ram_hit = engine.read_page(&mut ring, 0, 8192, &mut page)?;

    // 2. Stage write + flush durably with CRC32C WAL checkpoint and FlushFileBuffers
    engine.write_page(&mut ring, 0, page.as_slice())?;
    engine.flush_coalesced(&mut ring, true)?;
    Ok(())
}
```

</details>

<details>
<summary><strong>Inspect Live Desktop Console & Telemetry HTTP API (127.0.0.1:7878)</strong></summary>

When `rustdrive-fs.exe` runs with `--api-port 7878`, the decoupled desktop console (`ui/index.html`) polls real-time logical vs. physical throughput, IOPS, queue depth, cache hit ratio, adaptive policy state, and WAL health over local HTTP/JSON:

- `GET /api/telemetry` returns live logical/physical IOPS, MB/s, NVMe latency EWMA, cache usage, and integrity counters.
- `POST /api/config` updates cache budgets and independent module feature flags without unmounting.
- `POST /api/cache/clear` purges the read cache cleanly for reproducible cold-start benchmarking.

</details>

---

## Bare-Metal Benchmarks

<p align="center">
  <img src="docs/assets/benchmark-comparison.jpg" alt="RustDrive Bare-Metal Windows 11 NVMe Benchmark Results on KIOXIA BG6 1 TB SSD" width="100%" />
</p>

> [!NOTE]
> Every benchmark ran on real laptop hardware with zero synthetic shortcuts: **KIOXIA BG6 1024 GB PCIe Gen4 NVMe** (92.6% full, FW `11500107`, Intel RST VMD), **Intel Core i9-13900HX**, **32 GiB DDR5-4800**, **Windows 11 Build 26300**. Warm tests compare RAM against Windows Cache Manager (also in RAM). Cold tests enforce `FILE_FLAG_NO_BUFFERING`.

| Benchmark Workload | Windows Baseline | RustDrive Result | Verified Outcome |
|---|---|---|---|
| **Repeat 4K reads (1T, 16 MiB in RAM)** | Windows Cache Manager: `623.5 MB/s` | Embedded S3-FIFO: **`8,579.3 MB/s`** | **13.8x faster** (RAM vs. RAM) |
| **Multi-thread repeat 4K reads (8T)** | Same-process RAM ceiling | Embedded S3-FIFO: **`43,131.4 MB/s`** (`11.0M IOPS`) | Peak in-process cache bandwidth, `0.0 MB/s` SSD reads |
| **Cold 256K AI/ML shard stream (4T, 100% miss)** | Win32 Direct `ReadFile`: `4,160.5 MB/s` | Win11 `IORing` batched: **`5,347.4 MB/s`** | **1.29x faster** on uncached NVMe |
| **Cold 128K direct NVMe reads (4T, 100% miss)** | Win32 Direct `ReadFile`: `896.0 MB/s` (hot/GC) / `3,397.9 MB/s` (cool) | Win11 `IORing` batched: **`997.9 MB/s`** (hot) / **`5,229.1 MB/s`** (cool) | **1.11x to 1.54x faster** on uncached NVMe |
| **Cold 4K direct NVMe reads (4T, 100% miss)** | DiskSpd NTFS direct: `308.5K IOPS` | Win11 `IORing` batched: **`316.4K IOPS`** (`1,236 MB/s`) | **1.03x faster** on uncached random reads |
| **SQL 8 KB data pages (70R/30W + checkpoint)** | Win32 Direct 8 KB: `8,092 ops/sec` | Embedded `rustdrive-core`: **`29,591 ops/sec`** | **3.66x faster**, `73.5%` fewer writes |
| **Realistic 2.86:1 JSON writes (128 MiB, 4T)** | Win32 Direct (4T): `128.0 MiB` (`1,353.1 MB/s`) | Parallel LZ4 (4T): **`52.0 MiB`** (`746.4 MB/s`) | **59% less SSD wear** (`0.55x` vs SLC burst; beats `709 MB/s` TLC ceiling) |
| **Slow 2 ms backing disk (85% hot working set)** | Uncached 2 ms disk: `364.2 IOPS` | S3-FIFO cached: **`2,713.2 IOPS`** | **7.45x faster**, `86.5%` less backend I/O |
| **Virtual drive `X:\` via WinFsp (`N=3`)** | WinFsp passthrough: `113.7 MB/s` (Mixed) / `119.0 MB/s` (Cold 4K) | RustDrive `X:\`: **`159.1 ± 19.1 MB/s`** (Mixed) / **`421.0 ± 324.7 MB/s`** (Cold 4K) | **+40.0%** Mixed (`-64.6%` SSD traffic), **3.54x** Cold 4K |

<details>
<summary><strong>Expand Full 5-Domain Hardware Test Details (AI/ML, Vector DB, MSSQL, Build/Logs, Slow Disks)</strong></summary>
<br>

- **AI and ML Model Loading (`bench_use_cases`)**: Streaming 1,920 MiB of cold 256 KB `.safetensors`-style shards across 4 threads hit **`5,347.4 MB/s`** via Windows 11 `IORing` vs. `4,160.5 MB/s` via Win32 Direct (`1.29x`).
- **Embedded DB and Vector Search (`bench_use_cases`)**: On an 80% hot / 20% cold 4 KB single-threaded HNSW graph traversal, RustDrive matched Windows Cache Manager (`42,450` vs `42,954 reads/sec`, `0.99x`) while cutting physical SSD reads by **`82.0%`**. Unbatched 1T cold misses dominate wall time; batching cold leaves via `IORing` unlocks the full speedup.
- **SQL Server (MSSQL) Data vs. Log (`bench_use_cases`)**: 8 KB `.mdf` mixed OLTP pages hit **`29,591 ops/sec`** vs `8,092 ops/sec` (`3.66x`) with `73.5%` fewer physical writes. Strict `.ldf` `FlushFileBuffers` commits measured **`704.5 us/commit`** (`1,419 fsync TPS`) on raw flash.
- **Build Caches and Log Archival (`bench_use_cases`)**: 4-thread parallel LZ4 on realistic 2.86:1 unique JSON logs wrote `52.0 MiB` instead of `128.0 MiB` (`59%` wear reduction) at `746.4 MB/s`.
- **Slow Backing Disks (`bench_use_cases`)**: Against a 2 ms latency iSCSI/NAS/HDD model, S3-FIFO lifted throughput from `364.2 IOPS` to **`2,713.2 IOPS`** (`7.45x`) and eliminated `86.5%` of backend round-trips.

</details>

---

## Real-World Use Cases

| Domain | Target Mode | Practical Impact |
|---|---|---|
| **AI / ML Model & Dataset Loading** | Embedded `rustdrive-core` + `IORing` | Streams `.safetensors`, Parquet, and checkpoint shards at `5.35 GB/s` (`1.29x` over Win32 Direct) while keeping token/index metadata in S3-FIFO RAM. |
| **Embedded Databases & Vector Search** | Embedded `rustdrive-core` (SQLite VFS, LSM, HNSW) | Serves hot 4 KB/8 KB index pages from 64-shard S3-FIFO, turns random dirty pages into 128 KB sequential checkpoints, and recovers cleanly via CRC32C WAL. |
| **Game Engine Asset Streaming** | Embedded `rustdrive-core` + `IORing` | Batches 128 KB texture and geometry loads in a single Windows 11 `IORing` submission (`1.54x` over Win32 `ReadFile`) without GPU DirectStorage hooks. |
| **SQL Server (MSSQL) & OLTP** | Embedded for `.mdf`; `X:\` for slow iSCSI | `3.66x` faster 8 KB data-page workloads (`73.5%` fewer writes). Keep synchronous `.ldf` transaction logs on raw direct NVMe. |
| **CI/CD Build Caches & Log Archival** | Embedded or `X:\` | Cuts physical TLC flash wear by `59% to 62%` on realistic 2.86:1 logs and build outputs while auto-bypassing MP4, ZIP, and encrypted payloads. |
| **Slow Storage (iSCSI, SMB/NAS, HDD)** | Mounted `X:\` / `R:\` via WinFsp | Turns high-latency network or spinning storage into `421 MB/s` / `107.8K IOPS` cached volumes (`7.45x` measured on 2 ms backing). |

---

## Measured Limits and Trade-Offs

> [!IMPORTANT]
> Every limitation below was measured directly on hardware and kept visible by design.

- **Virtual Drive (`X:\`) vs. Local `C:\` NTFS**: WinFsp crosses the kernel/user boundary on every uncached I/O. Even tuned to `421 MB/s` (4K) and `1,083 MB/s` (128K sequential), kernel NTFS on a local Gen4 NVMe still wins (`1,205 MB/s` 4K, `4,751 MB/s` sequential). Use `X:\` for slow backing disks or wear reduction; use embedded `rustdrive-core` to beat local NTFS directly.
- **Inline Compression vs. Short SLC Bursts**: On realistic 2.86:1 JSON, 4-thread LZ4 (`746.4 MB/s`, `-59%` wear) beats sustained post-SLC TLC writes (`709 MB/s`), but trails short SLC bursts (`1,353 MB/s`). Single-thread LZ4 (`159.7 MB/s`, `-62%` wear) is strictly a wear-reduction trade-off on fast NVMe.
- **Synchronous Transaction Logs**: Strict per-commit `FlushFileBuffers` is hardware-bound (`438 to 705 us/commit`). RustDrive never defers acknowledged durable writes.

---

## Quick Start

### Prerequisites
- **Windows 11** (x64, Build 22621+ for native `IORing` v3)
- **Rust** stable toolchain (`rustup`)
- **WinFsp** (optional, required only for mounting the `X:\` virtual drive):
  ```powershell
  winget install --id WinFsp.WinFsp --exact
  ```

### Build, Test, and Benchmark

```powershell
# 1. Run all unit tests and 40-iteration randomized WAL crash-recovery tests
cargo test --workspace
cargo build --release --workspace

# 2. Run the apples-to-apples benchmark (Windows Cache Mgr vs. Win32 Direct vs. RustDrive)
cargo run --release -p rustdrive-core --example bench_honest_dev

# 3. Run the 5-domain real-world benchmark (AI/ML, Vector DB, MSSQL, Build/Logs, Slow Disk)
cargo run --release -p rustdrive-core --example bench_use_cases
```

<details>
<summary><strong>Mount Virtual Drive (X:\) and Launch the Desktop Console</strong></summary>

```powershell
# Start RustDrive on X:\ (or pass --mount R: if R:\ is free)
.\target\release\rustdrive-fs.exe --mount X: --backing .\backing_store --cache-mb 128 --dirty-mb 32 --api-port 7878

# Open the standalone white/graphite/blue desktop management console
pwsh -NoProfile -File .\ui\launch_desktop_app.ps1 -ApiPort 7878
```

Press `Ctrl+C` in the engine terminal to flush dirty buffers, checkpoint the WAL, and unmount cleanly. Full options are in [docs/BUILD_AND_INSTALL.md](docs/BUILD_AND_INSTALL.md).

</details>

---

## Engineering FAQ

<details>
<summary><strong>How does Windows 11 IORing compare to IOCP and Linux io_uring in Rust?</strong></summary>
<br>
Windows 11 <code>IORing</code> (<code>CreateIoRing</code>, <code>IORING_VERSION_3</code>) uses shared user/kernel submission and completion ring buffers similar to Linux <code>io_uring</code>, but scoped strictly to file I/O. Unlike traditional Win32 IOCP (which requires one <code>ReadFile</code>/<code>WriteFile</code> syscall per request), <code>SubmitIoRing</code> dispatches batches of 16 to 64 NVMe operations in one kernel transition, yielding 1.11x to 1.54x faster cold NVMe streaming on Windows 11.
</details>

<details>
<summary><strong>Why use S3-FIFO instead of plain LRU or W-TinyLFU?</strong></summary>
<br>
Plain LRU suffers from scan pollution and requires a write lock on every cache hit to move nodes to the head of the list. 64-shard S3-FIFO lets read hits take a shared <code>RwLock::read()</code> and increment a 2-bit saturating <code>AtomicU8</code> counter with zero heap allocations, while its 10% small FIFO filters out one-hit sequential scans before they touch the main cache.
</details>

<details>
<summary><strong>Can a user-mode WinFsp drive beat native NTFS on a local PCIe Gen4 NVMe SSD?</strong></summary>
<br>
No. Uncached reads and writes on WinFsp cross the kernel/user boundary twice per request. Even heavily tuned, WinFsp caps below native kernel NTFS on local Gen4 NVMe. To surpass local NTFS transparently for all unmodified Windows apps, the same <code>rustdrive-core</code> algorithms must run inside a kernel Volume Upper Filter driver (<code>windows-drivers-rs</code>).
</details>

<details>
<summary><strong>How is crash safety verified?</strong></summary>
<br>
<code>rustdrive-core</code> includes a 40-iteration randomized fault-injection test injecting torn headers, truncated payloads, and bit-flipped CRC32C records into the WAL. In addition, <code>benchmarks/integrity_suite.ps1</code> mounts <code>X:\</code> live, flushes a 4 MiB file, kills <code>rustdrive-fs.exe</code> with <code>Stop-Process -Force</code>, remounts, and verifies an identical SHA-256 hash.
</details>

---

## Repository Layout

```text
RustDrive/
├── crates/
│   ├── rustdrive-core/     # 64-shard S3-FIFO, Win11 IORing v3, 16-shard write combiner, CRC32C WAL, benchmarks
│   ├── rustdrive-fs/       # WinFsp virtual drive (X:\ / R:\) and local HTTP/JSON telemetry API
│   └── rustdrive-sim/      # Seeded cache policy simulator and architectural search
├── ui/                     # Standalone desktop management console (HTML/JS + Edge app launcher)
├── benchmarks/             # Live crash-recovery, memory-mapped I/O, and out-of-space verification script
└── docs/                   # Build guide and README visual assets
```
