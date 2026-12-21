use rustdrive_core::RustDriveEngine;
use rustdrive_core::config::EngineConfig;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Lightweight local-only (127.0.0.1) HTTP/JSON telemetry & control server.
/// Keeps the I/O engine 100% decoupled from the Phase 8 management UI.
pub fn spawn_control_server(
    engine: Arc<RustDriveEngine>,
    port: u16,
    running: Arc<AtomicBool>,
    ui_dir: PathBuf,
    bench_dir: PathBuf,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    listener.set_nonblocking(true)?;
    Ok(std::thread::spawn(move || {
        while running.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    handle_client(&mut stream, &engine, &ui_dir, &bench_dir);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }
    }))
}

fn respond(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(hdr.as_bytes());
    let _ = stream.write_all(body);
}

fn handle_client(
    stream: &mut TcpStream,
    engine: &RustDriveEngine,
    ui_dir: &PathBuf,
    bench_dir: &PathBuf,
) {
    let mut buf = [0u8; 16384];
    let Ok(n) = stream.read(&mut buf) else {
        return;
    };
    if n == 0 {
        return;
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let mut lines = req.lines();
    let first = lines.next().unwrap_or("");
    let parts: Vec<&str> = first.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0];
    let path = parts[1];

    if method == "OPTIONS" {
        respond(stream, "204 No Content", "text/plain", b"");
        return;
    }

    match (method, path) {
        ("GET", "/api/telemetry") => {
            let snap = engine.snapshot();
            let body = serde_json::to_vec(&snap).unwrap_or_else(|_| b"{}".to_vec());
            respond(stream, "200 OK", "application/json", &body);
        }
        ("POST", "/api/config") => {
            if let Some(idx) = req.find("\r\n\r\n") {
                let body_str = &req[idx + 4..];
                if let Ok(new_cfg) = serde_json::from_str::<EngineConfig>(body_str) {
                    engine.update_config(new_cfg);
                    let snap = engine.snapshot();
                    let out = serde_json::to_vec(&snap).unwrap_or_else(|_| b"{}".to_vec());
                    respond(stream, "200 OK", "application/json", &out);
                    return;
                }
            }
            respond(
                stream,
                "400 Bad Request",
                "application/json",
                br#"{"error":"invalid config json"}"#,
            );
        }
        ("POST", "/api/cache/clear") => {
            engine.cache.clear();
            respond(stream, "200 OK", "application/json", br#"{"cleared":true}"#);
        }
        ("GET", "/api/benchmarks") => {
            let p1 = std::fs::read_to_string(bench_dir.join("phase1_results/phase1_nvme_baseline.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
            let p3 = std::fs::read_to_string(bench_dir.join("phase3_results/phase3_passthrough_vs_ntfs.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
            let p7 = std::fs::read_to_string(bench_dir.join("phase7_results/phase7_comparison.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
            let combined = serde_json::json!({
                "phase1_ntfs": p1,
                "phase3_passthrough": p3,
                "phase7_comparison": p7,
            });
            let body = serde_json::to_vec(&combined).unwrap_or_else(|_| b"{}".to_vec());
            respond(stream, "200 OK", "application/json", &body);
        }
        ("GET", "/") | ("GET", "/index.html") => {
            let html = std::fs::read(ui_dir.join("index.html"))
                .unwrap_or_else(|_| b"<h1>RustDrive Engine Running</h1>".to_vec());
            respond(stream, "200 OK", "text/html; charset=utf-8", &html);
        }
        _ => {
            respond(stream, "404 Not Found", "text/plain", b"Not Found");
        }
    }
}
