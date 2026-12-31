//! "Start at sign-in": a desktop file in `~/.config/autostart`.

use std::path::PathBuf;

fn file() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")))?;
    Some(base.join("autostart").join(format!("{}.desktop", crate::APP_ID)))
}

pub fn is_enabled() -> bool {
    file().is_some_and(|f| f.exists())
}

pub fn set(enabled: bool, _elevated: bool) -> Result<(), String> {
    let file = file().ok_or("no home folder")?;
    if !enabled {
        return match std::fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("can't remove {}: {e}", file.display())),
            _ => Ok(()),
        };
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let text = format!(
        "[Desktop Entry]\nType=Application\nName=DeskLink\nExec=\"{}\"\nIcon={}\nX-KDE-autostart-phase=2\n",
        exe.display(),
        crate::APP_ID
    );
    std::fs::create_dir_all(file.parent().unwrap())
        .and_then(|_| std::fs::write(&file, text))
        .map_err(|e| format!("can't write {}: {e}", file.display()))
}
