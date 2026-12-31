//! The screens, in the desktop's logical pixels (what the mouse moves in).

use desklink_proto::Monitor;
use std::sync::Mutex;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1::ZxdgOutputManagerV1, zxdg_output_v1};

#[derive(Default)]
struct Output {
    id: u32,
    name: String,
    /// The mode, unrotated physical pixels.
    mode: (i32, i32),
    rotated: bool,
    pos: (i32, i32),
    size: (i32, i32),
}

#[derive(Default)]
struct State {
    outputs: Vec<Output>,
}

impl State {
    fn output(&mut self, id: u32) -> &mut Output {
        let i = self.outputs.iter().position(|o| o.id == id).unwrap_or_else(|| {
            self.outputs.push(Output { id, ..Default::default() });
            self.outputs.len() - 1
        });
        &mut self.outputs[i]
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(s: &mut Self, o: &wl_output::WlOutput, e: wl_output::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use wl_output::{Event, Transform::*};
        let out = s.output(o.id().protocol_id());
        match e {
            Event::Geometry { x, y, transform, .. } => {
                // Good enough where there is no xdg-output.
                out.pos = (x, y);
                out.rotated = matches!(transform, WEnum::Value(_90 | _270 | Flipped90 | Flipped270));
            }
            Event::Mode { flags: WEnum::Value(f), width, height, .. } if f.contains(wl_output::Mode::Current) => out.mode = (width, height),
            Event::Name { name } => out.name = name,
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for State {
    fn event(s: &mut Self, _: &zxdg_output_v1::ZxdgOutputV1, e: zxdg_output_v1::Event, id: &u32, _: &Connection, _: &QueueHandle<Self>) {
        match e {
            zxdg_output_v1::Event::LogicalPosition { x, y } => s.output(*id).pos = (x, y),
            zxdg_output_v1::Event::LogicalSize { width, height } => s.output(*id).size = (width, height),
            _ => {}
        }
    }
}

delegate_noop!(State: ZxdgOutputManagerV1);

fn query() -> Result<Vec<Monitor>, String> {
    let conn = Connection::connect_to_env().map_err(|e| format!("no Wayland desktop: {e}"))?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn).map_err(|e| e.to_string())?;
    let qh = queue.handle();
    let manager: Option<ZxdgOutputManagerV1> = globals.bind(&qh, 1..=3, ()).ok();
    let mut state = State::default();
    for g in globals.contents().clone_list().iter().filter(|g| g.interface == "wl_output") {
        let out: wl_output::WlOutput = globals.registry().bind(g.name, g.version.min(4), &qh, ());
        if let Some(m) = &manager {
            m.get_xdg_output(&out, &qh, out.id().protocol_id());
        }
    }
    for _ in 0..2 {
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
    }
    let mut list: Vec<Monitor> = state.outputs.into_iter().filter_map(monitor).collect();
    list.sort_by_key(|m| (m.x, m.y));
    // Wayland has no "main screen": the one at the origin, or else the first.
    let main = list.iter().position(|m| (m.x, m.y) == (0, 0)).unwrap_or(0);
    if let Some(m) = list.get_mut(main) {
        m.primary = true;
    }
    Ok(list)
}

fn monitor(o: Output) -> Option<Monitor> {
    let physical = if o.rotated { (o.mode.1, o.mode.0) } else { o.mode };
    let (width, height) = if o.size.0 > 0 { o.size } else { physical };
    if width <= 0 || height <= 0 {
        return None;
    }
    let scale = (physical.0 as f64 * 100.0 / width as f64).round();
    Some(Monitor {
        x: o.pos.0,
        y: o.pos.1,
        width,
        height,
        scale_percent: if physical.0 > 0 { scale as u16 } else { 100 },
        primary: false,
        name: o.name,
    })
}

/// The last answer: injecting a move needs the size of the desktop, and a
/// desktop that is busy changing may show no screens for a moment.
static LAST: Mutex<Vec<Monitor>> = Mutex::new(Vec::new());

pub fn monitors() -> Vec<Monitor> {
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    match query() {
        Ok(m) if !m.is_empty() => *last = m,
        Ok(_) => {}
        Err(e) => log::warn!("can't read the screens: {e}"),
    }
    last.clone()
}

/// x, y, width, height around all screens, without asking the desktop again.
pub(crate) fn bounds() -> (i32, i32, i32, i32) {
    let last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let x = last.iter().map(|m| m.x).min().unwrap_or(0);
    let y = last.iter().map(|m| m.y).min().unwrap_or(0);
    let right = last.iter().map(|m| m.x + m.width).max().unwrap_or(1);
    let bottom = last.iter().map(|m| m.y + m.height).max().unwrap_or(1);
    (x, y, (right - x).max(1), (bottom - y).max(1))
}

/// Wayland programs can't choose where their windows open.
pub fn centred_on_tray_screen(_width: f32, _height: f32, _title_bar: f32) -> Option<(i32, i32)> {
    None
}

/// Blocks, calling `changed` whenever the desktop says something about its
/// screens. Returns when the connection ends.
pub(crate) fn watch(changed: impl Fn() + 'static) -> Result<(), String> {
    struct Watch(Box<dyn Fn()>);
    impl Dispatch<wl_registry::WlRegistry, ()> for Watch {
        fn event(w: &mut Self, r: &wl_registry::WlRegistry, e: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
            match e {
                wl_registry::Event::Global { name, interface, version } if interface == "wl_output" => {
                    let _: wl_output::WlOutput = r.bind(name, version.min(4), qh, ());
                }
                wl_registry::Event::GlobalRemove { .. } => (w.0)(),
                _ => {}
            }
        }
    }
    impl Dispatch<wl_output::WlOutput, ()> for Watch {
        fn event(w: &mut Self, _: &wl_output::WlOutput, _: wl_output::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
            (w.0)();
        }
    }
    let conn = Connection::connect_to_env().map_err(|e| e.to_string())?;
    let mut queue = conn.new_event_queue();
    conn.display().get_registry(&queue.handle(), ());
    let mut state = Watch(Box::new(changed));
    loop {
        queue.blocking_dispatch(&mut state).map_err(|e| e.to_string())?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaled_and_rotated_screens() {
        let o = |mode, rotated, size| Output { mode, rotated, size, ..Default::default() };
        let m = monitor(o((3840, 2160), false, (2560, 1440))).unwrap();
        assert_eq!((m.width, m.height, m.scale_percent), (2560, 1440, 150));
        let m = monitor(o((1920, 1080), true, (1080, 1920))).unwrap();
        assert_eq!((m.width, m.height, m.scale_percent), (1080, 1920, 100));
        let m = monitor(o((1920, 1080), true, (0, 0))).unwrap();
        assert_eq!((m.width, m.height), (1080, 1920));
        assert!(monitor(o((0, 0), false, (0, 0))).is_none());
    }
}
