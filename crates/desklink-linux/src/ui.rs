//! Message boxes, questions and notifications. The daemon has no windows of
//! its own: `kdialog` (KDE) or `zenity` (others) shows them.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Windows needs COM set up per thread; nothing here.
pub struct ComGuard(());

pub fn com_init() -> ComGuard {
    ComGuard(())
}

/// Wayland doesn't tell which window is in front.
pub fn foreground_window() -> isize {
    0
}

pub fn folder_for_window(_window: isize) -> Option<PathBuf> {
    None
}

/// Runs a dialog program: its exit code and first line of output, or `None`
/// if it isn't installed.
fn dialog(program: &str, args: &[&str]) -> Option<(i32, String)> {
    let out = Command::new(program).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    let line = String::from_utf8_lossy(&out.stdout).lines().next().unwrap_or("").to_string();
    Some((out.status.code().unwrap_or(-1), line))
}

/// zenity reads its text as markup.
fn escaped(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Three buttons; closing the window is the last one.
fn ask(title: &str, text: &str, buttons: [&str; 3]) -> usize {
    let [a, b, c] = buttons;
    let kde = dialog(
        "kdialog",
        &["--title", title, "--yes-label", a, "--no-label", b, "--cancel-label", c, "--yesnocancel", text],
    );
    if let Some((code, _)) = kde {
        return if (0..2).contains(&code) { code as usize } else { 2 };
    }
    let text = escaped(text);
    match dialog("zenity", &["--question", "--title", title, "--text", &text, "--ok-label", a, "--cancel-label", c, "--extra-button", b]) {
        Some((0, _)) => 0,
        Some((_, out)) if out == b => 1,
        Some(_) => 2,
        None => {
            log::warn!("can't ask \"{title}\": neither kdialog nor zenity is installed");
            2
        }
    }
}

fn message(title: &str, text: &str, kde: &str, zenity: &str) {
    if dialog("kdialog", &["--title", title, kde, text]).is_none()
        && dialog("zenity", &[zenity, "--title", title, "--text", &escaped(text)]).is_none()
    {
        notify(title, text);
    }
}

pub fn show_error(title: &str, text: &str) {
    message(title, text, "--error", "--error");
}

pub fn show_info(title: &str, text: &str) {
    message(title, text, "--msgbox", "--info");
}

/// A notification from the desktop, gone after a few seconds.
pub fn notify(title: &str, text: &str) {
    let send = async {
        let bus = zbus::Connection::session().await?;
        let hints = std::collections::HashMap::from([("desktop-entry", zbus::Variant::from(crate::APP_ID))]);
        bus.call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &("DeskLink", 0u32, crate::APP_ID, title, escaped(text), Vec::<&str>::new(), hints, -1i32),
        )
        .await?;
        zbus::Result::Ok(())
    };
    if let Err(e) = async_io::block_on(send) {
        log::debug!("notification: {e}");
    }
}

pub fn downloads_folder() -> PathBuf {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/tmp".into()));
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config"));
    std::fs::read_to_string(config.join("user-dirs.dirs"))
        .ok()
        .and_then(|t| user_dir(&t, "XDG_DOWNLOAD_DIR", &home))
        .unwrap_or_else(|| home.join("Downloads"))
}

/// A line like `XDG_DOWNLOAD_DIR="$HOME/Downloads"`.
fn user_dir(text: &str, name: &str, home: &Path) -> Option<PathBuf> {
    let value = text.lines().find_map(|l| l.trim().strip_prefix(name)?.strip_prefix('='))?.trim().trim_matches('"');
    Some(match value.strip_prefix("$HOME") {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None => PathBuf::from(value),
    })
}

pub fn pick_folder(initial: &Path, title: &str) -> Option<PathBuf> {
    let start = initial.display().to_string();
    let (code, path) = dialog("kdialog", &["--title", title, "--getexistingdirectory", &start])
        .or_else(|| dialog("zenity", &["--file-selection", "--directory", "--title", title, "--filename", &format!("{start}/")]))?;
    (code == 0 && !path.is_empty()).then(|| path.into())
}

#[derive(Debug, PartialEq, Eq)]
pub enum Confirm {
    Copy,
    ChooseFolder,
    Cancel,
}

pub fn confirm(title: &str, text: &str) -> Confirm {
    match ask(title, text, ["Copy here", "Choose a folder…", "Cancel"]) {
        0 => Confirm::Copy,
        1 => Confirm::ChooseFolder,
        _ => Confirm::Cancel,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictChoice {
    Replace,
    KeepBoth,
    Skip,
}

/// "File already exists": asked for each file.
pub fn ask_conflict(existing: &Path, incoming_size: u64) -> ConflictChoice {
    let text = format!(
        "{} already exists.\n\nThe new file is {}.",
        existing.display(),
        desklink_core::files::human_size(incoming_size)
    );
    match ask("DeskLink: file exists", &text, ["Replace", "Keep both", "Skip"]) {
        0 => ConflictChoice::Replace,
        1 => ConflictChoice::KeepBoth,
        _ => ConflictChoice::Skip,
    }
}

/// Put text on the clipboard (the settings window's "Copy" of the log).
pub fn copy_text(text: &str) -> bool {
    crate::clipboard::copy_text(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_downloads_folder() {
        let home = Path::new("/home/me");
        let text = "# comment\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\nXDG_DOWNLOAD_DIR=\"$HOME/Загрузки\"\n";
        assert_eq!(user_dir(text, "XDG_DOWNLOAD_DIR", home), Some("/home/me/Загрузки".into()));
        assert_eq!(user_dir("XDG_DOWNLOAD_DIR=\"/data/dl\"", "XDG_DOWNLOAD_DIR", home), Some("/data/dl".into()));
        assert_eq!(user_dir(text, "XDG_MUSIC_DIR", home), None);
    }
}
