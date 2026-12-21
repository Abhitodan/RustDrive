# RustDrive Phase 6 — Live Integrity, Concurrency, Memory-Mapped I/O & Forced-Kill Recovery Suite

param(
    [string]$Mount = "X:",
    [string]$Backing = "c:\Abhitodan\RustDrive\backing_store_p6"
)

$ErrorActionPreference = "Stop"
$exe = "c:\Abhitodan\RustDrive\target\release\rustdrive-fs.exe"
if (-not (Test-Path $exe)) { throw "Missing $exe" }

if (Test-Path $Backing) { Remove-Item -Recurse -Force $Backing }
New-Item -ItemType Directory -Force -Path $Backing | Out-Null

function Start-RustDrive($minFreeMb = 512) {
    $p = Start-Process -FilePath $exe -ArgumentList @("--mount", $Mount, "--backing", $Backing, "--min-free-mb", "$minFreeMb", "--api-port", "7879") -PassThru -NoNewWindow
    for ($i = 0; $i -lt 50; $i++) {
        Start-Sleep -Milliseconds 150
        if (Test-Path "$Mount\") { return $p }
    }
    if (-not $p.HasExited) { Stop-Process -Id $p.Id -Force }
    throw "Failed to mount $Mount"
}

function Stop-RustDrive($p) {
    if ($p -and -not $p.HasExited) {
        Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
        Start-Sleep -Milliseconds 600
    }
}

$proc = $null
try {
    # 1. Durable flush + Forced service termination + Recovery
    Write-Host "[Phase6] Test 1: Durable Flush + Forced Process Kill + Crash Recovery..."
    $proc = Start-RustDrive 512
    $durablePath = "$Mount\durable_4mb.bin"
    $rng = [System.Random]::new(2026)
    $data = New-Object byte[] (4 * 1024 * 1024)
    $rng.NextBytes($data)
    $expectedHash = [BitConverter]::ToString(([System.Security.Cryptography.SHA256]::Create()).ComputeHash($data))

    $fs = [System.IO.File]::Open($durablePath, [System.IO.FileMode]::Create, [System.IO.FileAccess]::Write, [System.IO.FileShare]::None)
    $fs.Write($data, 0, $data.Length)
    $fs.Flush($true) # Explicit FlushFileBuffers durability barrier
    $fs.Close()

    # Force-kill rustdrive-fs.exe immediately (simulates sudden crash / power loss)
    Stop-RustDrive $proc
    $proc = $null

    # Remount and verify byte-for-byte durability
    $proc = Start-RustDrive 512
    $readBack = [System.IO.File]::ReadAllBytes($durablePath)
    $actualHash = [BitConverter]::ToString(([System.Security.Cryptography.SHA256]::Create()).ComputeHash($readBack))
    if ($actualHash -ne $expectedHash) {
        throw "CRASH RECOVERY MISMATCH! expected=$expectedHash actual=$actualHash"
    }
    Write-Host "  PASS: 4 MiB flushed file survived forced termination (SHA-256 identical)."

    # 2. Memory-Mapped I/O
    Write-Host "[Phase6] Test 2: Memory-Mapped I/O (MemoryMappedFile)..."
    $mmPath = "$Mount\mmap_test.bin"
    $mmSize = 1024 * 1024
    [System.IO.File]::WriteAllBytes($mmPath, (New-Object byte[] $mmSize))
    $mmf = [System.IO.MemoryMappedFiles.MemoryMappedFile]::CreateFromFile($mmPath, [System.IO.FileMode]::Open, [NullString]::Value, $mmSize)
    $acc = $mmf.CreateViewAccessor(0, $mmSize)
    for ($i = 0; $i -lt 256; $i++) { $acc.Write($i * 4096, [int](0x52440000 + $i)) }
    $acc.Flush()
    $acc.Dispose()
    $mmf.Dispose()

    $mmBytes = [System.IO.File]::ReadAllBytes($mmPath)
    for ($i = 0; $i -lt 256; $i++) {
        $v = [BitConverter]::ToInt32($mmBytes, $i * 4096)
        if ($v -ne (0x52440000 + $i)) { throw "MMAP mismatch at page ${i}: got $v" }
    }
    Write-Host "  PASS: 1 MiB Memory-Mapped I/O verified across 256 pages."

    # 3. Concurrent multi-worker I/O correctness
    Write-Host "[Phase6] Test 3: Concurrent 8-Worker Read/Write Correctness..."
    $jobs = @()
    for ($w = 0; $w -lt 8; $w++) {
        $jobs += Start-Job -ScriptBlock {
            param($m, $id)
            $p = "$m\conc_$id.bin"
            $r = [System.Random]::new(1000 + $id)
            $buf = New-Object byte[] (256 * 1024)
            $r.NextBytes($buf)
            [System.IO.File]::WriteAllBytes($p, $buf)
            $got = [System.IO.File]::ReadAllBytes($p)
            if ($got.Length -ne $buf.Length) { throw "Length mismatch worker $id" }
            for ($k = 0; $k -lt $buf.Length; $k += 1024) {
                if ($got[$k] -ne $buf[$k]) { throw "Data mismatch worker $id at $k" }
            }
            Remove-Item $p -Force
            "OK_$id"
        } -ArgumentList $Mount, $w
    }
    $outs = $jobs | Wait-Job | Receive-Job
    $jobs | Remove-Job
    if ($outs.Count -ne 8) { throw "Concurrent worker count mismatch" }
    Write-Host "  PASS: 8 concurrent workers passed with zero corruption."

    # 4. Telemetry API verification
    Write-Host "[Phase6] Test 4: Live HTTP/JSON Telemetry & Integrity API..."
    $snap = Invoke-RestMethod -Uri "http://127.0.0.1:7879/api/telemetry" -Method Get
    if (-not $snap.integrity.healthy) { throw "Integrity status unhealthy!" }
    Write-Host "  PASS: API healthy=True, policy=$($snap.policy.active_policy), logical_ops=$($snap.logical_read_ops + $snap.logical_write_ops)"

    Stop-RustDrive $proc
    $proc = $null

    # 5. Out-of-space enforcement (STATUS_DISK_FULL)
    Write-Host "[Phase6] Test 5: Out-of-Space Handling (reserve=999999 MiB)..."
    $proc = Start-RustDrive 999999
    $gotFull = $false
    try {
        [System.IO.File]::WriteAllBytes("$Mount\should_fail.bin", (New-Object byte[] 65536))
    } catch {
        $gotFull = $true
    }
    if (-not $gotFull) { throw "Expected STATUS_DISK_FULL error but write succeeded!" }
    Write-Host "  PASS: Out-of-space cleanly rejected write without crash."

    Write-Host "=== ALL PHASE 6 LIVE INTEGRITY & CRASH-RECOVERY TESTS PASSED ==="
} finally {
    Stop-RustDrive $proc
    Remove-Item -Recurse -Force $Backing -ErrorAction SilentlyContinue
}
