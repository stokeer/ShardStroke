//! Automation: commands from another program (the `shard-mcp` bridge an AI assistant drives) over a local TCP
//! connection. Off unless Settings > General > Automation is on or `SHARD_CONTROL=1`. It listens on 127.0.0.1 only
//! and writes its port and a random token to `<config>/control.json`; every request must carry that token.
//!
//! One JSON object per line each way: `{"token", "id", "cmd", "args"}` in, `{"id", "ok", "result" | "error"}` out.
//! The commands run on the UI thread between frames (`AppState::control_poll`), so every edit shows at once.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};

pub struct Request {
    pub cmd: String,
    pub args: Value,
    pub reply: Sender<Result<Value, String>>,
}

static QUEUE: OnceLock<Mutex<Receiver<Request>>> = OnceLock::new();

/// Requests waiting for the UI thread.
pub fn pending() -> Vec<Request> {
    let Some(q) = QUEUE.get() else { return Vec::new() };
    let Ok(rx) = q.lock() else { return Vec::new() };
    rx.try_iter().collect()
}

pub fn running() -> bool {
    QUEUE.get().is_some()
}

fn token() -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let mut x = (t as u64) ^ ((std::process::id() as u64) << 32) ^ 0x9e37_79b9_7f4a_7c15;
    (0..4)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            format!("{x:016x}")
        })
        .collect()
}

/// Start listening (once). Returns the port.
pub fn start() -> Result<u16, String> {
    if QUEUE.get().is_some() {
        return Err("already running".into());
    }
    let port = std::env::var("SHARD_CONTROL_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(47_821u16);
    let listener = TcpListener::bind(("127.0.0.1", port)).or_else(|_| TcpListener::bind(("127.0.0.1", 0))).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let tok = token();
    if let Some(dir) = crate::config::config_dir() {
        let _ = std::fs::create_dir_all(&dir);
        let info = json!({ "port": port, "token": tok, "pid": std::process::id() });
        std::fs::write(dir.join("control.json"), info.to_string()).map_err(|e| e.to_string())?;
    }
    let (tx, rx) = channel::<Request>();
    let _ = QUEUE.set(Mutex::new(rx));
    std::thread::Builder::new()
        .name("control".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let (tx, tok) = (tx.clone(), tok.clone());
                let _ = std::thread::Builder::new().name("control-conn".into()).spawn(move || serve(stream, tx, tok));
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(port)
}

fn serve(stream: TcpStream, tx: Sender<Request>, tok: String) {
    let Ok(mut out) = stream.try_clone() else { return };
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let answer = if msg.get("token").and_then(Value::as_str) != Some(tok.as_str()) {
            json!({ "id": id, "ok": false, "error": "bad token" })
        } else {
            let (rtx, rrx) = channel();
            let req = Request { cmd: msg.get("cmd").and_then(Value::as_str).unwrap_or("").to_string(), args: msg.get("args").cloned().unwrap_or(json!({})), reply: rtx };
            if tx.send(req).is_err() {
                break;
            }
            crate::wake();
            match rrx.recv_timeout(std::time::Duration::from_secs(120)) {
                Ok(Ok(v)) => json!({ "id": id, "ok": true, "result": v }),
                Ok(Err(e)) => json!({ "id": id, "ok": false, "error": e }),
                Err(_) => json!({ "id": id, "ok": false, "error": "the app did not answer in time" }),
            }
        };
        if writeln!(out, "{answer}").is_err() {
            break;
        }
    }
}

/// Standard base64 (for PNG pictures in the answers).
pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        s.push(T[(n >> 18) as usize & 63] as char);
        s.push(T[(n >> 12) as usize & 63] as char);
        s.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        s.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    s
}

/// PNG bytes of tightly packed RGBA8.
pub fn png(w: u32, h: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut wr = enc.write_header().map_err(|e| e.to_string())?;
        wr.write_image_data(rgba).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn base64_matches_the_standard() {
        assert_eq!(super::base64(b"Man"), "TWFu");
        assert_eq!(super::base64(b"Ma"), "TWE=");
        assert_eq!(super::base64(b"M"), "TQ==");
        assert_eq!(super::base64(b""), "");
    }
}
