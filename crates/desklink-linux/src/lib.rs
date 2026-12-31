//! Linux platform layer for DeskLink (Wayland desktops; made for KDE Plasma).
//!
//! The same modules and names as `desklink-win`, so the daemon and the
//! settings window use either one as `platform`. What works differently:
//!
//! * Positions are the desktop's logical pixels, not physical ones.
//! * Input is injected through `/dev/uinput` (the package's udev rule lets
//!   the signed-in user open it).
//! * Wayland doesn't show programs the mouse. The desktop hands it over at the
//!   screen edges we ask for ([`capture::Capture::set_exits`]), after the user
//!   allowed that once.

#![cfg(target_os = "linux")]

pub mod autostart;
pub mod capture;
pub mod clipboard;
pub mod cursor;
pub mod desktop;
pub mod display;
pub mod dragdrop;
pub mod elevation;
pub mod fullscreen;
pub mod image;
pub mod inject;
pub mod instance;
pub mod keymap;
pub mod pipe;
pub mod session;
pub mod transfer;
pub mod tray;
pub mod ui;

/// The desktop file's name; the portals know DeskLink by it.
pub const APP_ID: &str = "io.github.zeroskew.DeskLink";

/// Nothing to do: Wayland positions don't depend on the process.
pub fn init_dpi_awareness() -> bool {
    true
}

/// Windows needs this to bring its cursor back; here the desktop does that.
pub fn on_hard_crash(_handler: fn(String)) {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessPriority {
    Normal,
    AboveNormal,
    High,
}

/// Raising the priority takes root on Linux; the default does fine.
pub fn set_process_priority(_p: ProcessPriority) {}

pub fn raise_thread_priority(_critical: bool) {}
