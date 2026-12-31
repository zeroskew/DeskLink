//! The desktop hides the cursor itself while it hands us the mouse, and
//! Wayland has no way to hide it otherwise.

pub fn hide() {}

/// True if it was hidden (never).
pub fn show() -> bool {
    false
}

pub fn repair() {}
