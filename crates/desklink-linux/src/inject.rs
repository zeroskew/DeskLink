//! Input injection through `/dev/uinput`: a virtual mouse and keyboard, which
//! the desktop treats like real ones.
//!
//! The injector remembers every key and button it pressed, so `release_all`
//! can always undo them.

use crate::keymap;
use desklink_proto::{InputEvent, Key, LockKeys, MouseButton};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::sync::Mutex;

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const REL_HWHEEL: u16 = 6;
const REL_WHEEL: u16 = 8;
const REL_WHEEL_HI_RES: u16 = 11;
const REL_HWHEEL_HI_RES: u16 = 12;

// linux/uinput.h
const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_SETUP: libc::c_ulong = 0x405C_5503;
const UI_ABS_SETUP: libc::c_ulong = 0x401C_5504;
const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
const UI_SET_RELBIT: libc::c_ulong = 0x4004_5566;
const UI_SET_ABSBIT: libc::c_ulong = 0x4004_5567;

/// Absolute positions go from 0 to this, across the whole desktop.
const ABS_MAX: i32 = 0xFFFF;

#[repr(C)]
struct Setup {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
struct AbsSetup {
    code: u16,
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

struct Device(File);

impl Device {
    fn create(name: &str, product: u16, keys: impl Iterator<Item = u16>, rel: &[u16], abs: &[u16]) -> std::io::Result<Device> {
        let file = File::options().write(true).open("/dev/uinput")?;
        let fd = file.as_raw_fd();
        let check = |r: libc::c_int| if r < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) };
        let set = |request, value: u16| check(unsafe { libc::ioctl(fd, request as _, value as libc::c_int) });
        set(UI_SET_EVBIT, EV_KEY)?;
        for k in keys {
            set(UI_SET_KEYBIT, k)?;
        }
        for r in rel {
            set(UI_SET_EVBIT, EV_REL)?;
            set(UI_SET_RELBIT, *r)?;
        }
        for &code in abs {
            set(UI_SET_EVBIT, EV_ABS)?;
            set(UI_SET_ABSBIT, code)?;
            let a = AbsSetup { code, value: 0, minimum: 0, maximum: ABS_MAX, fuzz: 0, flat: 0, resolution: 0 };
            check(unsafe { libc::ioctl(fd, UI_ABS_SETUP as _, &raw const a) })?;
        }
        // BUS_VIRTUAL; the vendor is made up ("DL").
        let mut s = Setup { bustype: 6, vendor: 0x444C, product, version: 1, name: [0; 80], ff_effects_max: 0 };
        s.name[..name.len()].copy_from_slice(name.as_bytes());
        check(unsafe { libc::ioctl(fd, UI_DEV_SETUP as _, &raw const s) })?;
        check(unsafe { libc::ioctl(fd, UI_DEV_CREATE as _) })?;
        Ok(Device(file))
    }

    /// These changes as one report.
    fn send(&mut self, events: &[(u16, u16, i32)]) {
        let mut bytes = Vec::with_capacity((events.len() + 1) * size_of::<libc::input_event>());
        for &(kind, code, value) in events.iter().chain(&[(EV_SYN, 0, 0)]) {
            bytes.extend([0; size_of::<libc::timeval>()]); // the kernel fills in the time
            bytes.extend(kind.to_ne_bytes());
            bytes.extend(code.to_ne_bytes());
            bytes.extend(value.to_ne_bytes());
        }
        if let Err(e) = self.0.write_all(&bytes) {
            log::debug!("uinput: {e}");
        }
    }
}

struct Devices {
    mouse: Device,
    keyboard: Device,
    /// Last absolute position sent.
    abs: (i32, i32),
}

/// Kept until DeskLink exits: the desktop takes a moment to notice new ones.
static DEVICES: Mutex<Option<Devices>> = Mutex::new(None);
/// Where we last put the cursor (Wayland doesn't tell where it is).
static POSITION: Mutex<(i32, i32)> = Mutex::new((0, 0));

fn with_devices(f: impl FnOnce(&mut Devices)) {
    if let Some(d) = DEVICES.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        f(d);
    }
}

fn create_devices() -> std::io::Result<Devices> {
    let buttons = 0x110..=0x114u16;
    Ok(Devices {
        mouse: Device::create("DeskLink mouse", 1, buttons, &[REL_WHEEL, REL_HWHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES], &[0, 1])?,
        keyboard: Device::create("DeskLink keyboard", 2, keymap::all_codes(), &[], &[])?,
        abs: (-1, -1),
    })
}

#[derive(Default)]
pub struct Injector {
    held_keys: BTreeSet<Key>,
    held_buttons: Vec<MouseButton>,
    /// Wheel motion not yet worth a full notch (x, y).
    wheel: (i32, i32),
}

impl Injector {
    pub fn new() -> Self {
        let mut devices = DEVICES.lock().unwrap_or_else(|e| e.into_inner());
        if devices.is_none() {
            match create_devices() {
                Ok(d) => *devices = Some(d),
                Err(e) => log::error!(
                    "other PCs can't control this one: no access to /dev/uinput ({e}). After installing DeskLink, sign out and in once"
                ),
            }
        }
        Self::default()
    }

    pub fn apply(&mut self, ev: InputEvent) {
        match ev {
            InputEvent::MouseMove { dx, dy } => {
                let (x, y) = self.position();
                self.move_to(x + dx, y + dy);
            }
            InputEvent::MouseRaw { .. } => {}
            InputEvent::MouseButton { button, down } => self.button(button, down),
            InputEvent::Wheel { dx, dy } => self.wheel(dx, dy),
            InputEvent::Key { key, down } => self.key(key, down),
        }
    }

    /// Programs older than high-resolution wheels only count full notches.
    fn wheel(&mut self, dx: i32, dy: i32) {
        let mut out = Vec::new();
        for (d, sum, fine, notch) in
            [(dx, &mut self.wheel.0, REL_HWHEEL_HI_RES, REL_HWHEEL), (dy, &mut self.wheel.1, REL_WHEEL_HI_RES, REL_WHEEL)]
        {
            if d == 0 {
                continue;
            }
            out.push((EV_REL, fine, d));
            *sum += d;
            if *sum / 120 != 0 {
                out.push((EV_REL, notch, *sum / 120));
                *sum %= 120;
            }
        }
        if !out.is_empty() {
            with_devices(|d| d.mouse.send(&out));
        }
    }

    pub fn front_holds_mouse(&mut self) -> bool {
        false
    }

    pub fn position(&mut self) -> (i32, i32) {
        cursor_pos()
    }

    pub fn move_to(&mut self, x: i32, y: i32) -> (i32, i32) {
        move_cursor((x, y))
    }

    pub fn key(&mut self, key: Key, down: bool) {
        let Some(code) = keymap::to_evdev(key) else {
            log::debug!("no Linux key for {key:?}");
            return;
        };
        if down {
            self.held_keys.insert(key);
        } else if !self.held_keys.remove(&key) {
            return; // never pressed by us
        }
        with_devices(|d| d.keyboard.send(&[(EV_KEY, code, down as i32)]));
    }

    pub fn button(&mut self, button: MouseButton, down: bool) {
        if down {
            self.mark_held(button);
        } else if let Some(i) = self.held_buttons.iter().position(|&b| b == button) {
            self.held_buttons.swap_remove(i);
        } else {
            return;
        }
        with_devices(|d| d.mouse.send(&[(EV_KEY, keymap::button_code(button), down as i32)]));
    }

    pub fn mark_held(&mut self, button: MouseButton) {
        if !self.held_buttons.contains(&button) {
            self.held_buttons.push(button);
        }
    }

    /// Releases every key and button this injector pressed. Idempotent.
    pub fn release_all(&mut self) {
        for key in std::mem::take(&mut self.held_keys).into_iter().rev() {
            if let Some(code) = keymap::to_evdev(key) {
                with_devices(|d| d.keyboard.send(&[(EV_KEY, code, 0)]));
            }
        }
        for button in std::mem::take(&mut self.held_buttons) {
            with_devices(|d| d.mouse.send(&[(EV_KEY, keymap::button_code(button), 0)]));
        }
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
    }
}

/// Desktop position -> 0..=ABS_MAX, aiming at the middle of the pixel.
fn absolute(p: i32, origin: i32, size: i32) -> i32 {
    let range = ABS_MAX as i64 + 1;
    ((((p - origin) as i64 * 2 + 1) * range) / (size as i64 * 2)).clamp(0, ABS_MAX as i64) as i32
}

fn move_cursor(p: (i32, i32)) -> (i32, i32) {
    let (x, y, w, h) = crate::display::bounds();
    let p = (p.0.clamp(x, x + w - 1), p.1.clamp(y, y + h - 1));
    let to = (absolute(p.0, x, w), absolute(p.1, y, h));
    with_devices(|d| {
        // The kernel drops a report without changes, but the real mouse may
        // have moved the cursor since: change it by a hair first.
        if d.abs == to {
            d.mouse.send(&[(EV_ABS, 0, to.0 ^ 1), (EV_ABS, 1, to.1 ^ 1)]);
        }
        d.mouse.send(&[(EV_ABS, 0, to.0), (EV_ABS, 1, to.1)]);
        d.abs = to;
    });
    note_position(p);
    p
}

pub(crate) fn note_position(p: (i32, i32)) {
    *POSITION.lock().unwrap_or_else(|e| e.into_inner()) = p;
}

pub fn cursor_pos() -> (i32, i32) {
    *POSITION.lock().unwrap_or_else(|e| e.into_inner())
}

/// Place the cursor. While the desktop still hands us the mouse, it does that
/// itself when it takes the mouse back.
pub fn set_cursor_pos(p: (i32, i32)) {
    note_position(p);
    if !crate::capture::place_on_release(p) {
        move_cursor(p);
    }
}

/// Programs can't ask for these on Wayland (and nothing depends on them).
pub fn lock_keys() -> LockKeys {
    LockKeys::default()
}

/// Always "no": the core only asks to find out about dragged files.
pub fn left_button_down() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_positions_land_on_their_pixel() {
        for (origin, size) in [(0, 1919), (0, 938), (-1920, 5760), (0, 3840)] {
            for p in [origin, origin + 1, origin + size / 2, origin + size - 1] {
                let a = absolute(p, origin, size);
                // How libinput maps it back.
                let back = a as f64 * size as f64 / (ABS_MAX as f64 + 1.0);
                assert_eq!(back.floor() as i32 + origin, p, "{p} of {size}");
            }
        }
    }

    #[test]
    fn kernel_struct_sizes() {
        assert_eq!(size_of::<Setup>(), 0x5C);
        assert_eq!(size_of::<AbsSetup>(), 0x1C);
        assert_eq!(size_of::<libc::input_event>(), 24);
    }
}
