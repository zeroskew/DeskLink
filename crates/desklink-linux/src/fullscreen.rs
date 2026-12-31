//! Wayland doesn't tell which program holds the mouse. The desktop doesn't
//! hand the mouse over at a screen edge while a game has it locked.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Screen;

pub fn screen() -> Option<Screen> {
    None
}

#[derive(Default)]
pub struct Confine;

impl Confine {
    pub fn set(&mut self, _screen: Option<Screen>) {}
}
