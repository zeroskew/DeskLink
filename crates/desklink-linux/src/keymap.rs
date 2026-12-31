//! Linux key codes (`input-event-codes.h`) <-> USB HID usages.

use desklink_proto::{Key, MouseButton};

/// Consumer-page keys (usage <= 0xFF) are encoded as 0x0C00 | usage.
pub const CONSUMER: u16 = 0x0C00;

/// Key code of each HID usage from 0x00, as in the kernel's own table (0: none).
#[rustfmt::skip]
const KEYBOARD: [u16; 0x92] = [
    0, 0, 0, 0, 30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, // 00: a..l
    50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44, 2, 3, // 10: m..z 1 2
    4, 5, 6, 7, 8, 9, 10, 11, 28, 1, 14, 15, 57, 12, 13, 26, // 20: 3..0 Enter Esc Backspace Tab Space - = [
    27, 43, 43, 39, 40, 41, 51, 52, 53, 58, 59, 60, 61, 62, 63, 64, // 30: ] \ # ; ' ` , . / Caps F1..F6
    65, 66, 67, 68, 87, 88, 99, 70, 119, 110, 102, 104, 111, 107, 109, 106, // 40: F7..F12 PrtSc Scroll Pause Ins Home PgUp Del End PgDn Right
    105, 108, 103, 69, 98, 55, 74, 78, 96, 79, 80, 81, 75, 76, 77, 71, // 50: Left Down Up Num, keypad / * - + Enter 1..7
    72, 73, 82, 83, 86, 127, 116, 117, 183, 184, 185, 186, 187, 188, 189, 190, // 60: keypad 8 9 0 . <> Menu Power = F13..F20
    191, 192, 193, 194, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 70: F21..F24
    0, 0, 0, 0, 0, 0, 0, 89, 93, 124, 92, 94, 0, 0, 0, 0, // 80: Japanese keys
    122, 123, // 90: Hangul, Hanja
];

/// 0xE0..=0xE7: left Ctrl Shift Alt Win, right Ctrl Shift Alt Win.
const MODIFIERS: [u16; 8] = [29, 42, 56, 125, 97, 54, 100, 126];

/// (consumer usage, key code): mute, volume, play, next, previous, stop.
const MEDIA: [(u16, u16); 7] = [(0xE2, 113), (0xE9, 115), (0xEA, 114), (0xCD, 164), (0xB5, 163), (0xB6, 165), (0xB7, 166)];

pub fn to_evdev(key: Key) -> Option<u16> {
    if key.0 & 0xFF00 == CONSUMER {
        return MEDIA.iter().find(|m| m.0 == key.0 & 0xFF).map(|m| m.1);
    }
    let code = match key.0 {
        k @ 0xE0..=0xE7 => MODIFIERS[k as usize - 0xE0],
        k => *KEYBOARD.get(k as usize)?,
    };
    (code != 0).then_some(code)
}

pub fn from_evdev(code: u32) -> Option<Key> {
    let code = u16::try_from(code).ok().filter(|c| *c != 0)?;
    let find = |table: &[u16], base: u16| table.iter().position(|c| *c == code).map(|i| Key(base + i as u16));
    find(&KEYBOARD, 0)
        .or_else(|| find(&MODIFIERS, 0xE0))
        .or_else(|| MEDIA.iter().find(|m| m.1 == code).map(|m| Key(CONSUMER | m.0)))
}

/// Every key code DeskLink may press.
pub fn all_codes() -> impl Iterator<Item = u16> {
    KEYBOARD.into_iter().chain(MODIFIERS).chain(MEDIA.map(|m| m.1)).filter(|c| *c != 0)
}

const BUTTONS: [(MouseButton, u16); 5] = [
    (MouseButton::Left, 0x110),
    (MouseButton::Right, 0x111),
    (MouseButton::Middle, 0x112),
    (MouseButton::X1, 0x113),
    (MouseButton::X2, 0x114),
];

pub fn button_code(b: MouseButton) -> u16 {
    BUTTONS.iter().find(|x| x.0 == b).unwrap().1
}

pub fn button_from_code(code: u32) -> Option<MouseButton> {
    // Some mice report their side buttons as "forward" and "back".
    let code = match code {
        0x115 => 0x114,
        0x116 => 0x113,
        c => c,
    };
    BUTTONS.iter().find(|x| x.1 as u32 == code).map(|x| x.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_keys() {
        for (hid, code) in [
            (0x04, 30), (0x1D, 44), (0x27, 11), (0x28, 28), (0x29, 1), (0x2C, 57), (0x39, 58), (0x3A, 59), (0x45, 88),
            (0x46, 99), (0x48, 119), (0x4C, 111), (0x4F, 106), (0x52, 103), (0x53, 69), (0x58, 96), (0x62, 82), (0x64, 86),
            (0x65, 127), (0x68, 183), (0x73, 194), (0x87, 89), (0x8B, 94), (0xE0, 29), (0xE3, 125), (0xE6, 100), (0x0CE9, 115),
        ] {
            assert_eq!(to_evdev(Key(hid)), Some(code), "hid {hid:#x}");
            assert_eq!(from_evdev(code as u32), Some(Key(hid)), "code {code}");
        }
    }

    #[test]
    fn every_key_survives_the_round_trip() {
        for code in all_codes() {
            assert_eq!(to_evdev(from_evdev(code as u32).unwrap()), Some(code));
        }
        assert_eq!(from_evdev(0), None);
        assert_eq!(to_evdev(Key(0xFFFF)), None);
    }
}
