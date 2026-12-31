//! Talking to the running DeskLink: requests go through sockets in the user's
//! runtime folder. Connecting asks "are you there?", a byte is the request.

use crate::pipe;
use crossbeam_channel::{Receiver, bounded};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

const STOP: &str = "stop";
const CLOSE_SETTINGS: &str = "close-settings";
const CLOSE_UPDATE: &str = "close-update";

fn listen_on(name: &str) -> Result<Receiver<()>, String> {
    let listener = pipe::listen(name)?;
    let (tx, rx) = bounded(1);
    std::thread::Builder::new()
        .name("dl-requests".into())
        .spawn(move || {
            for mut s in listener.incoming().flatten() {
                let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
                if s.read(&mut [0]).is_ok_and(|n| n == 1) {
                    let _ = tx.try_send(());
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(rx)
}

fn signal(name: &str) -> bool {
    UnixStream::connect(pipe::path(name)).and_then(|mut s| s.write_all(&[1])).is_ok()
}

fn alive(name: &str) -> bool {
    UnixStream::connect(pipe::path(name)).is_ok()
}

/// Listen for `desklink stop`; the receiver gets one message when asked.
pub fn listen_for_stop() -> Result<Receiver<()>, String> {
    listen_on(STOP)
}

/// Ask the running DeskLink to exit cleanly and wait (bounded) until it has.
/// Returns false if no DeskLink was listening.
pub fn request_stop(wait: Duration) -> bool {
    request_on(STOP, wait)
}

fn request_on(name: &str, wait: Duration) -> bool {
    if !signal(name) {
        return false;
    }
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline && alive(name) {
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Is a DeskLink already running for this user?
pub fn is_running() -> bool {
    alive(STOP)
}

/// The self-update's requests. DeskLink answers them with "the package manager
/// updates this one" (see the daemon's `update.rs`).
pub fn listen_for_update_check() -> Result<Receiver<()>, String> {
    listen_on("update-check")
}

pub fn listen_for_update_apply() -> Result<Receiver<()>, String> {
    listen_on("update-apply")
}

pub fn request_update_check() -> bool {
    signal("update-check")
}

pub fn request_update_apply() -> bool {
    signal("update-apply")
}

/// Block until process `pid` has exited.
pub fn wait_for_process(pid: u32) {
    while std::path::Path::new(&format!("/proc/{pid}")).exists() {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Held by the open settings window.
pub struct SettingsLock(#[allow(dead_code)] File);

/// One settings window per user. Wayland doesn't let a program bring a window
/// to the front, so one that is open already is closed and opened afresh.
pub fn settings_lock(_window_title: &str) -> Option<SettingsLock> {
    window_lock("settings", CLOSE_SETTINGS)
}

/// One update window per user (`desklink update`).
pub fn update_window_lock(_window_title: &str) -> Option<SettingsLock> {
    window_lock("update", CLOSE_UPDATE)
}

fn window_lock(name: &str, close: &str) -> Option<SettingsLock> {
    std::fs::create_dir_all(pipe::dir()).ok()?;
    let file = File::create(pipe::dir().join(format!("{name}.lock"))).ok()?;
    if file.try_lock().is_ok() {
        return Some(SettingsLock(file));
    }
    signal(close);
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(50));
        if file.try_lock().is_ok() {
            return Some(SettingsLock(file));
        }
    }
    None
}

/// Settings window: the receiver gets a message when it should close.
pub fn listen_for_close_settings() -> Result<Receiver<()>, String> {
    listen_on(CLOSE_SETTINGS)
}

/// DeskLink is exiting: close the settings window, if open.
pub fn close_settings() {
    signal(CLOSE_SETTINGS);
}

// Windows only: consoles, jobs and who may take the foreground.
pub fn end_startup_cursor() {}
pub fn attach_parent_console() {}
pub fn detach_console() {}
pub fn allow_foreground_handoff() {}
pub fn escape_job() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_request_reaches_the_listener() {
        // Its own name: the real one would stop a DeskLink running here.
        let name = format!("stop-test-{}", std::process::id());
        assert!(!request_on(&name, Duration::ZERO));
        let rx = listen_on(&name).expect("listen");
        // Asking whether it runs is not a request.
        assert!(alive(&name));
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        assert!(request_on(&name, Duration::from_millis(100)));
        assert!(rx.recv_timeout(Duration::from_secs(2)).is_ok());
        let _ = std::fs::remove_file(pipe::path(&name));
    }
}
