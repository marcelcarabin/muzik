//! The terminal UI's connection to the background player (see `daemon.rs`).

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::Msg;

pub struct Remote {
    out: UnixStream,
    // Mirrored from the daemon's state messages.
    pub paused: bool,
    pub loading: bool,
    pub position: f64,
    pub volume: u32,
}

/// Connect to a running daemon, if there is one.
pub fn dial() -> Option<UnixStream> {
    UnixStream::connect(crate::socket_path()).ok()
}

impl Remote {
    /// Connect to the daemon, starting it first when it is not running.
    /// Everything the daemon sends arrives on `tx`.
    pub fn connect(tx: Sender<Msg>) -> Result<Self, String> {
        let stream = match dial() {
            Some(stream) => stream,
            None => spawn_daemon()?,
        };
        let out = stream.try_clone().map_err(|e| e.to_string())?;
        thread::spawn(move || {
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    if tx.send(Msg::Server(value)).is_err() {
                        return;
                    }
                }
            }
            let _ = tx.send(Msg::Lost);
        });
        Ok(Self { out, paused: false, loading: false, position: 0.0, volume: 70 })
    }

    pub fn send(&mut self, message: Value) {
        let _ = self.out.write_all(format!("{message}\n").as_bytes());
    }

    pub fn paused(&self) -> bool {
        self.paused
    }

    pub fn position(&self) -> f64 {
        self.position
    }

    pub fn volume(&self) -> u32 {
        self.volume
    }
}

fn spawn_daemon() -> Result<UnixStream, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut child = Command::new(exe)
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("could not start the background player: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(stream) = dial() {
            return Ok(stream);
        }
        if let Ok(Some(_)) = child.try_wait() {
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }
    // The child also exits when another daemon won the race to start.
    if let Some(stream) = dial() {
        return Ok(stream);
    }
    Err("the background player did not start; run `muzik daemon` to see why".into())
}
