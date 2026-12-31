//! Input from `/dev/uinput` reaches the lock screen and password prompts like
//! a real keyboard's, so no screen refuses it.

pub fn input_elsewhere() -> bool {
    false
}

pub fn screensaver_running() -> bool {
    false
}

pub fn close_screensaver() -> String {
    String::new()
}
