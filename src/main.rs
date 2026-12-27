mod download;
mod native;
mod sabr;

use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;

use serde_json::{json, Value};

fn send(out_tx: &mpsc::Sender<Value>, msg: Value) {
    let _ = out_tx.send(msg);
}

fn parse_args() -> Args {
    let args: Vec<String> = std::env::args().collect();
    let mut parallel_chunks = 1;
    for arg in args.iter().skip(1) {
        if arg == "--parallel-chunks" || arg == "-p" {
            if let Some(val) = args.iter().position(|a| a == arg) {
                if let Some(num) = args.get(val + 1).as_deref().and_then(|s| s.parse().ok()) {
                    parallel_chunks = num;
                }
            }
        }
    }
    Args { parallel_chunks }
}

struct Args {
    parallel_chunks: usize,
}

fn main() {
    // Simple command-line parsing for --parallel-chunks N
    let args = parse_args();
    
    // Channel for commands coming from stdin (read by a helper thread).
    let (cmd_tx, cmd_rx) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut reader = stdin.lock();
        loop {
            // Read one native messaging frame (4-byte LE length prefix + payload).
            let mut len_buf = [0u8; 4];
            if reader.read_exact(&mut len_buf).is_err() {
                break;
            }
            let len = u32::from_le_bytes(len_buf) as usize;
            if len == 0 || len > 10 * 1024 * 1024 {
                break;
            }
            let mut buf = vec![0u8; len];
            if reader.read_exact(&mut buf).is_err() {
                break;
            }
            let msg: Value = match serde_json::from_slice(&buf) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if cmd_tx.send(msg).is_err() {
                break;
            }
        }
    });

    // Channel for messages produced by the download tasks.
    let (out_tx, out_rx) = mpsc::channel::<Value>();
    let mut tasks: HashMap<String, Arc<AtomicBool>> = HashMap::new();

    // Main loop: drain out_rx, and process any pending commands.
    loop {
        // Drain any messages produced by background download tasks.
        while let Ok(m) = out_rx.try_recv() {
            if native::write_frame(&mut std::io::stdout(), &m).is_err() {
                break;
            }
        }

        // Check for a command.
        match cmd_rx.try_recv() {
            Ok(cmd) => {
                handle_message(&cmd, &mut tasks, &out_tx);
            }
            Err(mpsc::TryRecvError::Empty) => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                // Drain any final queued replies (e.g. PING / OPEN_PATH) before exiting
                while let Ok(m) = out_rx.try_recv() {
                    let _ = native::write_frame(&mut std::io::stdout(), &m);
                }
                // Signal all active background download threads to stop cleanly
                for flag in tasks.values() {
                    flag.store(true, Ordering::Relaxed);
                }
                break;
            }
        }
    }
}

fn handle_message(msg: &Value, tasks: &mut HashMap<String, Arc<AtomicBool>>, out_tx: &mpsc::Sender<Value>) {
    let msg_type = msg
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    match msg_type.as_str() {
        "PING" => {
            send(out_tx, json!({"ok": true, "version": "0.1.0"}));
        }
        "START" => {
            let task_id = msg["taskId"].as_str().unwrap_or("").to_string();
            let url = msg["url"].as_str().unwrap_or("").to_string();
            let quality = msg["quality"].as_str().unwrap_or("best").to_string();
            let start_time = msg["startTime"].as_str().map(|s| s.to_string());
            let end_time = msg["endTime"].as_str().map(|s| s.to_string());
            let cookies = parse_cookies(msg.get("cookies").cloned());
            let parallel_chunks = msg.get("parallelChunks").and_then(|v| v.as_u64()).unwrap_or(1) as usize;
            // Create a cancel flag for this task.
            let cancel = Arc::new(AtomicBool::new(false));
            tasks.insert(task_id.clone(), cancel.clone());
            let tx = out_tx.clone();
            let cancel_flag = cancel.clone();
            std::thread::spawn(move || {
                download::run_download(
                    task_id,
                    tx,
                    cancel,
                    url,
                    quality,
                    start_time,
                    end_time,
                    cookies,
                    parallel_chunks,
                );
            });
        }
        "CANCEL" => {
            let task_id = msg["taskId"].as_str().unwrap_or("").to_string();
            if let Some(flag) = tasks.get(&task_id) {
                flag.store(true, Ordering::Relaxed);
            }
            send(
                out_tx,
                json!({"type": "CANCELLED", "taskId": task_id}),
            );
        }
        "OPEN_PATH" => {
            let file_path = msg["filePath"].as_str().unwrap_or("").to_string();
            let show_in_folder = msg["showInFolder"].as_bool().unwrap_or(false);
            let ok = open_path(&file_path, show_in_folder);
            send(out_tx, json!({"ok": ok}));
        }
        _ => {}
    }
}

fn parse_cookies(v: Option<Value>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(Value::Array(arr)) = v {
        for c in arr {
            if let (Some(name), Some(value)) = (
                c.get("name").and_then(|x| x.as_str()),
                c.get("value").and_then(|x| x.as_str()),
            ) {
                out.push((name.to_string(), value.to_string()));
            }
        }
    }
    out
}

fn open_path(path: &str, show_in_folder: bool) -> bool {
    if path.is_empty() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let p = std::path::Path::new(path);
        let clean = path.replace('"', "");
        let mut cmd = std::process::Command::new("explorer.exe");
        if show_in_folder {
            if p.is_file() {
                cmd.raw_arg(format!("/select,\"{}\"", clean));
            } else if let Some(parent) = p.parent() {
                cmd.arg(parent);
            } else {
                cmd.arg(path);
            }
        } else {
            cmd.arg(path);
        }
        cmd.spawn().is_ok()
    }
    #[cfg(target_os = "macos")]
    {
        let args: Vec<String> = if show_in_folder {
            vec!["-R".to_string(), path.to_string()]
        } else {
            vec![path.to_string()]
        };
        std::process::Command::new("open").args(&args).spawn().is_ok()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let target = if show_in_folder {
            std::path::Path::new(path)
                .parent()
                .unwrap_or_else(|| std::path::Path::new("/"))
                .to_string_lossy()
                .to_string()
        } else {
            path.to_string()
        };
        std::process::Command::new("xdg-open").arg(target).spawn().is_ok()
    }
}
