//! Sends the headset's log to the desktop app while it gathers logs for a bug report
//! (`ServerMessage::LogCapture`): beta testers rarely have developer mode, so `adb logcat` is
//! not an option, but an app may run `logcat` itself and read its own process's lines. Those
//! include OpenLink's and those of the system libraries loaded into it (the OpenXR runtime, the
//! decoder, AAudio), which is most of what goes wrong on the headset.

use openlink_client::{ClientState, LogSender};
use openlink_protocol::LogStream;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often the request is looked at and gathered lines are sent.
const TICK: Duration = Duration::from_millis(100);
/// Datagrams sent per tick at most, so a burst (logcat's backlog when it starts) does not
/// crowd out video and tracking on the link: ~1.2 MB/s.
const MAX_PER_TICK: usize = 100;

pub fn spawn(sender: LogSender, state: Arc<Mutex<ClientState>>, stop: Arc<AtomicBool>) {
    let spawned = std::thread::Builder::new().name("logcat".into()).spawn(move || run(sender, state, stop));
    if let Err(e) = spawned {
        log::error!("cannot start the log thread: {e}");
    }
}

struct Running {
    child: Child,
    lines: Receiver<String>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run(mut sender: LogSender, state: Arc<Mutex<ClientState>>, stop: Arc<AtomicBool>) {
    let mut running: Option<Running> = None;
    let mut pending = String::new();
    while !stop.load(Ordering::Acquire) {
        let wanted = state.lock().unwrap().log_capture_requested();
        if wanted && running.is_none() {
            log::info!("sending this headset's log to the desktop app");
            sender.send(LogStream::Properties, &properties());
            match start() {
                Ok(r) => running = Some(r),
                Err(e) => {
                    let line = format!("OpenLink: cannot run logcat: {e}\n");
                    log::warn!("{}", line.trim_end());
                    sender.send(LogStream::Logcat, &line);
                    // Not again until the next capture.
                    while state.lock().unwrap().log_capture_requested() && !stop.load(Ordering::Acquire) {
                        std::thread::sleep(TICK);
                    }
                    continue;
                }
            }
        } else if !wanted && running.is_some() {
            running = None;
            pending.clear();
            log::info!("stopped sending this headset's log");
        }

        if let Some(r) = &running {
            let mut sent = 0;
            let mut ended = false;
            while sent < MAX_PER_TICK {
                match r.lines.try_recv() {
                    Ok(line) => {
                        pending.push_str(&line);
                        pending.push('\n');
                        if pending.len() >= openlink_protocol::MAX_LOG_TEXT {
                            sent += sender.send(LogStream::Logcat, &pending);
                            pending.clear();
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        ended = true;
                        break;
                    }
                }
            }
            if !pending.is_empty() && sent < MAX_PER_TICK {
                sender.send(LogStream::Logcat, &pending);
                pending.clear();
            }
            if ended {
                sender.send(LogStream::Logcat, "OpenLink: logcat ended\n");
                running = None;
                // Started again on the next tick if still wanted.
            }
            if sent >= MAX_PER_TICK {
                continue; // more waiting: no pause
            }
        }
        std::thread::sleep(TICK);
    }
}

/// `logcat` for this process, from its oldest kept line on (so a capture started just after a
/// problem still has it), then following.
fn start() -> std::io::Result<Running> {
    let mut child = Command::new("/system/bin/logcat")
        .args(["-v", "threadtime", "-v", "year"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, lines) = mpsc::channel();
    std::thread::Builder::new().name("logcat-read".into()).spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    })?;
    Ok(Running { child, lines })
}

/// The headset's system properties, as far as an app may read them.
fn properties() -> String {
    let started = Instant::now();
    match Command::new("/system/bin/getprop").stdin(Stdio::null()).output() {
        Ok(out) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&format!("(getprop took {} ms)\n", started.elapsed().as_millis()));
            text
        }
        Err(e) => format!("cannot run getprop: {e}\n"),
    }
}
