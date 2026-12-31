//! The tray icon (StatusNotifierItem). A click opens the settings window, the
//! right button shows the menu.

use crossbeam_channel::{Receiver, Sender, unbounded};
use ksni::blocking::{Handle, TrayMethods};

/// The icons of the Windows version: PNGs in an .ico.
const ON_ICO: &[u8] = include_bytes!("../../desklink-win/assets/on.ico");
const IDLE_ICO: &[u8] = include_bytes!("../../desklink-win/assets/idle.ico");
const OFF_ICO: &[u8] = include_bytes!("../../desklink-win/assets/off.ico");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEvent {
    Open,
    /// "Disable" / "Enable".
    Toggle,
    CheckUpdate,
    ApplyUpdate,
    Exit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayState {
    /// Light blue: connected to at least one PC.
    Connected,
    /// Dark blue: running, no PC connected.
    Waiting,
    /// Grey: sharing disabled from the menu.
    Disabled,
}

struct Item {
    tx: Sender<TrayEvent>,
    state: TrayState,
    tooltip: String,
}

impl ksni::Tray for Item {
    fn id(&self) -> String {
        crate::APP_ID.into()
    }

    fn title(&self) -> String {
        "DeskLink".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        icons(match self.state {
            TrayState::Connected => ON_ICO,
            TrayState::Waiting => IDLE_ICO,
            TrayState::Disabled => OFF_ICO,
        })
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip { title: self.tooltip.clone(), ..Default::default() }
    }

    fn activate(&mut self, _: i32, _: i32, _: Option<String>) {
        let _ = self.tx.send(TrayEvent::Open);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        let item = |label: &str, event: TrayEvent| -> ksni::MenuItem<Self> {
            ksni::menu::StandardItem {
                label: label.into(),
                activate: Box::new(move |t: &mut Item, _| {
                    let _ = t.tx.send(event);
                }),
                ..Default::default()
            }
            .into()
        };
        vec![
            item("Open DeskLink", TrayEvent::Open),
            item(if self.state == TrayState::Disabled { "Enable" } else { "Disable" }, TrayEvent::Toggle),
            ksni::MenuItem::Separator,
            item("Exit", TrayEvent::Exit),
        ]
    }
}

/// The small pictures of an .ico, as the tray wants them (ARGB).
fn icons(ico: &[u8]) -> Vec<ksni::Icon> {
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    ico[6..]
        .chunks_exact(16)
        .take(count)
        .filter(|e| matches!(e[0], 16 | 24 | 32 | 48 | 64))
        .filter_map(|e| {
            let at = |o: usize| u32::from_le_bytes([e[o], e[o + 1], e[o + 2], e[o + 3]]) as usize;
            let (w, h, rgba) = crate::image::decode_png(ico.get(at(12)..at(12) + at(8))?).ok()?;
            let data = rgba.chunks_exact(4).flat_map(|p| [p[3], p[0], p[1], p[2]]).collect();
            Some(ksni::Icon { width: w as i32, height: h as i32, data })
        })
        .collect()
}

/// For the self-update, which the package manager does here.
#[derive(Clone, Copy)]
pub struct TrayHandle;

impl TrayHandle {
    pub fn set_update_ready(&self, _version: Option<String>) {}

    pub fn notify(&self, title: &str, text: &str) {
        crate::ui::notify(title, text);
    }
}

pub struct Tray {
    handle: Handle<Item>,
    events: Receiver<TrayEvent>,
}

impl Tray {
    pub fn start() -> Result<Tray, String> {
        let (tx, events) = unbounded();
        let handle = Item { tx, state: TrayState::Waiting, tooltip: "DeskLink".into() }
            // At sign-in the panel may start after us.
            .assume_sni_available(true)
            .spawn()
            .map_err(|e| format!("can't add the icon to the tray: {e}"))?;
        Ok(Tray { handle, events })
    }

    pub fn events(&self) -> &Receiver<TrayEvent> {
        &self.events
    }

    pub fn handle(&self) -> TrayHandle {
        TrayHandle
    }

    pub fn set_status(&self, state: TrayState, tooltip: &str) {
        self.handle.update(|t| {
            t.state = state;
            t.tooltip = tooltip.to_string();
        });
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.handle.shutdown().wait();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn icons_decode() {
        for ico in [super::ON_ICO, super::IDLE_ICO, super::OFF_ICO] {
            let sizes: Vec<i32> = super::icons(ico).iter().map(|i| i.width).collect();
            assert_eq!(sizes, [16, 24, 32, 48, 64]);
        }
    }
}
