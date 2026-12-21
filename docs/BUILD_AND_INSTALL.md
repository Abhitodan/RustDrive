# RustDrive — Build, Installation & Operations Guide

## 1. Prerequisites
- Windows 11 (x64), Rust stable (`rustc 1.100.0`, `x86_64-pc-windows-msvc`), Visual Studio Build Tools
- **WinFsp** (`winget install --id WinFsp.WinFsp --exact`) — installs `WinFsp.sys` and `C:\Program Files (x86)\WinFsp\bin\winfsp-x64.dll`
- **Microsoft DiskSpd** (`winget install --id Microsoft.DiskSpd --exact`) — required only for running benchmark suites

## 2. Build & Test
```powershell
cd c:\Abhitodan\RustDrive
cargo test --workspace
cargo build --release --workspace
```

## 3. Running the Simulator (Phase 2)
```powershell
cargo run --release -p rustdrive-sim -- --seed 42 --ops 50000 --cache-blocks 2048
# Outputs: benchmarks/phase2_results/simulation_results.csv & .json
```

## 4. Mounting RustDrive Virtual Filesystem (Phases 3–6)
```powershell
# Optimized mode (default mount X:; use --mount R: once R: is free)
.\target\release\rustdrive-fs.exe --mount X: --backing c:\Abhitodan\RustDrive\backing_store --cache-mb 128 --dirty-mb 32 --api-port 7878

# Pure unoptimized passthrough mode (for overhead comparison)
.\target\release\rustdrive-fs.exe --mount X: --backing c:\Abhitodan\RustDrive\backing_store --passthrough --api-port 7878
```
Press `Ctrl+C` to flush all dirty buffers, checkpoint the WAL, and unmount gracefully.

## 5. Launching the Management Console (Phase 8)
The desktop console is completely independent of the storage engine and communicates over `http://127.0.0.1:7878/api/*`:
```powershell
pwsh -NoProfile -File .\ui\launch_desktop_app.ps1 -ApiPort 7878
```

## 6. Running Verification & Benchmark Suites
```powershell
# Phase 1b: Native NVMe baseline
pwsh -NoProfile -ExecutionPolicy Bypass -File .\benchmarks\phase1_baseline.ps1

# Phase 3: WinFsp passthrough overhead vs. native NTFS
pwsh -NoProfile -ExecutionPolicy Bypass -File .\benchmarks\phase3_passthrough_bench.ps1

# Phase 6: Live integrity, memory-mapped I/O, concurrency, out-of-space & forced-kill crash recovery
pwsh -NoProfile -ExecutionPolicy Bypass -File .\benchmarks\phase6_integrity_suite.ps1

# Phase 7: Multi-trial comparative benchmark (NTFS vs. Passthrough vs. Optimized, N=3)
pwsh -NoProfile -ExecutionPolicy Bypass -File .\benchmarks\phase7_benchmark.ps1
```
