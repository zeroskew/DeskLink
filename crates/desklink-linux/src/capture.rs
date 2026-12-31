//! This PC's keyboard and mouse going to another one.
//!
//! Wayland shows programs neither the mouse nor the keyboard. The desktop's
//! "input capture" portal does it for us: we name the parts of the screen
//! edges that lead to other PCs, and when the cursor pushes against one, the
//! desktop hands us all input until we give it back. The user is asked once
//! whether DeskLink may do that.
//!
//! Two threads: one talks to the portal (D-Bus), the other reads the input
//! (libei) and forwards it straight away.
//!
//! What stays impossible: noticing that someone uses this PC's own mouse
//! while another PC controls it, and hotkeys while the input is ours.

use crate::keymap;
use ashpd::desktop::input_capture::*;
use ashpd::desktop::{PersistMode, Session};
use crossbeam_channel::{Receiver, Sender, unbounded};
use desklink_proto::{Edge, InputEvent, Key};
use futures_channel::mpsc;
use futures_util::{FutureExt, StreamExt, select};
use reis::ei;
use reis::event::{DeviceCapability, EiEvent};
use std::collections::BTreeSet;
use std::num::NonZeroU32;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq)]
pub enum CaptureEvent {
    /// Input to forward (only produced while grabbed).
    Input(InputEvent),
    /// The cursor pushes against an edge that leads to another PC.
    CursorMoved { x: i32, y: i32 },
    /// A registered hotkey was pressed (while grabbed). It isn't forwarded.
    Hotkey(u32),
    /// The grab ended without `ungrab`.
    GrabReleased(ReleaseReason),
    // Windows only.
    HookRestored { mouse: bool, keyboard: bool },
    LocalActivity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReleaseReason {
    /// A hotkey with `release_grab` fired.
    Hotkey(u32),
    /// The desktop took the input back (its own emergency shortcut, the lock
    /// screen, ...).
    Desktop,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hotkey {
    pub id: u32,
    /// Exact set of modifier keys (HID 0xE0..=0xE7) that must be held.
    pub modifiers: Vec<Key>,
    pub key: Key,
    /// End the grab when fired.
    pub release_grab: bool,
}

/// Part of a screen edge that leads to another PC: its first and last pixel.
pub type Exit = (Edge, (i32, i32), (i32, i32));

pub const DEFAULT_DRIFT_MIN_PX: u32 = 16;
pub const DEFAULT_DRIFT_WINDOW_MS: u32 = 500;

/// The desktop has handed us the input, and the core didn't want it (yet):
/// give it back after this long.
const UNWANTED_AFTER: Duration = Duration::from_millis(120);
/// `ungrab` is followed by the new cursor position; wait this long for it.
const PLACE_WAIT: Duration = Duration::from_millis(30);
/// After a failure, try again this much later.
const RETRY: Duration = Duration::from_secs(10);

enum Cmd {
    Exits(Vec<Exit>),
    Release,
    Place((i32, i32)),
    Quit,
}

struct Shared {
    tx: Sender<CaptureEvent>,
    cmds: mpsc::UnboundedSender<Cmd>,
    grabbed: AtomicBool,
    hotkeys: Mutex<Vec<Hotkey>>,
}

impl Shared {
    fn emit(&self, e: CaptureEvent) {
        let _ = self.tx.send(e);
    }

    fn command(&self, c: Cmd) {
        let _ = self.cmds.unbounded_send(c);
    }
}

pub struct Capture {
    shared: Arc<Shared>,
    rx: Receiver<CaptureEvent>,
    thread: Option<JoinHandle<()>>,
}

/// A capture whose release waits for a cursor position.
static RELEASING: Mutex<Option<Arc<Shared>>> = Mutex::new(None);

/// Give the input back with the cursor at `p`; false if there is nothing to
/// give back.
pub(crate) fn place_on_release(p: (i32, i32)) -> bool {
    match RELEASING.lock().unwrap_or_else(|e| e.into_inner()).take() {
        Some(s) => {
            s.command(Cmd::Place(p));
            true
        }
        None => false,
    }
}

impl Capture {
    pub fn start() -> Result<Capture, String> {
        let (tx, rx) = unbounded();
        let (cmds, cmds_rx) = mpsc::unbounded();
        let shared = Arc::new(Shared { tx, cmds, grabbed: AtomicBool::new(false), hotkeys: Mutex::default() });
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("dl-capture".into())
            .spawn(move || async_io::block_on(portal_thread(s, cmds_rx)))
            .map_err(|e| e.to_string())?;
        Ok(Capture { shared, rx, thread: Some(thread) })
    }

    pub fn events(&self) -> &Receiver<CaptureEvent> {
        &self.rx
    }

    /// The parts of the screen edges that lead to other PCs now. Empty: the
    /// mouse stays here.
    pub fn set_exits(&self, exits: Vec<Exit>) {
        self.shared.command(Cmd::Exits(exits));
    }

    /// Forward the input. The desktop hides the cursor and keeps it in place.
    pub fn grab_carrying(&self, _anchor: (i32, i32), _carry_buttons: bool) {
        self.shared.grabbed.store(true, Release);
    }

    pub fn repark(&self, _anchor: (i32, i32)) {}

    pub fn ungrab(&self) {
        if self.shared.grabbed.swap(false, AcqRel) {
            release(&self.shared);
        }
    }

    pub fn ungrab_carrying(&self, _carry_buttons: bool) {
        self.ungrab();
    }

    pub fn left_held(&self) -> bool {
        false
    }

    /// Not possible on Wayland.
    pub fn watch_activity(&self, _mouse: bool, _buttons: bool, _keyboard: bool) {}

    pub fn set_drift_filter(&self, _min_px: u32, _window_ms: u32) {}

    pub fn set_hotkeys(&self, hotkeys: Vec<Hotkey>) {
        *self.shared.hotkeys.lock().unwrap() = hotkeys;
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.shared.command(Cmd::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        RELEASING.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

fn release(shared: &Arc<Shared>) {
    *RELEASING.lock().unwrap_or_else(|e| e.into_inner()) = Some(shared.clone());
    shared.command(Cmd::Release);
}

/// The user said no: ask again only after a restart of DeskLink.
static REFUSED: AtomicBool = AtomicBool::new(false);

async fn portal_thread(shared: Arc<Shared>, mut cmds: mpsc::UnboundedReceiver<Cmd>) {
    let mut exits: Vec<Exit> = Vec::new();
    loop {
        // Nothing to ask the user for until another PC is reachable.
        while exits.is_empty() || REFUSED.load(Relaxed) {
            match cmds.next().await {
                Some(Cmd::Exits(e)) => exits = e,
                Some(Cmd::Quit) | None => return,
                Some(_) => {}
            }
        }
        match run_session(&shared, &mut cmds, &mut exits).await {
            Ok(()) => return,
            Err(e) => {
                if shared.grabbed.swap(false, AcqRel) {
                    shared.emit(CaptureEvent::GrabReleased(ReleaseReason::Desktop));
                }
                if matches!(e, ashpd::Error::Response(_)) {
                    REFUSED.store(true, Relaxed);
                    log::warn!("not allowed to use this PC's keyboard and mouse on other PCs; restart DeskLink to be asked again");
                    continue;
                }
                log::warn!("capturing the mouse at the screen edges: {e}; trying again in {} s", RETRY.as_secs());
                let mut wait = std::pin::pin!(FutureExt::fuse(async_io::Timer::after(RETRY)));
                loop {
                    select! {
                        _ = wait => break,
                        c = cmds.next() => match c {
                            Some(Cmd::Exits(e)) => exits = e,
                            Some(Cmd::Quit) | None => return,
                            Some(_) => {}
                        },
                    }
                }
            }
        }
    }
}

/// `~/.local/state/desklink/input-capture`: the permission the user gave.
fn token_file() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/state")))?;
    Some(base.join("desklink").join("input-capture"))
}

async fn open_session(portal: &InputCapture) -> ashpd::Result<Session<InputCapture>> {
    let what = Capabilities::KEYBOARD | Capabilities::POINTER;
    if portal.version() < 2 {
        return Ok(portal.create_session(None, CreateSessionOptions::default().set_capabilities(what)).await?.0);
    }
    let session = portal.create_session2(Default::default()).await?;
    let file = token_file();
    let token = file.as_ref().and_then(|f| std::fs::read_to_string(f).ok());
    let options = StartOptions::default().set_capabilities(what).set_persist_mode(PersistMode::ExplicitlyRevoked).set_restore_token(token);
    let started = portal.start(&session, None, options).await?.response()?;
    // Each token works once.
    if let (Some(f), Some(t)) = (file, started.restore_token()) {
        let _ = f.parent().map(std::fs::create_dir_all);
        if let Err(e) = std::fs::write(&f, t) {
            log::warn!("can't save the permission to {}: {e}", f.display());
        }
    }
    Ok(session)
}

/// The portal wants the line between the last pixel and what is beyond.
fn barrier_line((edge, a, b): &Exit) -> (i32, i32, i32, i32) {
    match edge {
        Edge::Left => (a.0, a.1, a.0, b.1),
        Edge::Right => (a.0 + 1, a.1, a.0 + 1, b.1),
        Edge::Top => (a.0, a.1, b.0, a.1),
        Edge::Bottom => (a.0, a.1 + 1, b.0, a.1 + 1),
    }
}

/// The whole edge of the zone `exit` is on, for desktops that only take those.
fn whole_edge(exit: &Exit, zones: &[Region]) -> Option<Exit> {
    let (edge, p, _) = *exit;
    let z = zones.iter().find(|z| {
        let (x, y, w, h) = (z.x_offset(), z.y_offset(), z.width() as i32, z.height() as i32);
        (x..x + w).contains(&p.0) && (y..y + h).contains(&p.1)
    })?;
    let (x, y) = (z.x_offset(), z.y_offset());
    let (r, b) = (x + z.width() as i32 - 1, y + z.height() as i32 - 1);
    Some(match edge {
        Edge::Left => (edge, (x, y), (x, b)),
        Edge::Right => (edge, (r, y), (r, b)),
        Edge::Top => (edge, (x, y), (r, y)),
        Edge::Bottom => (edge, (x, b), (r, b)),
    })
}

/// The pixel of `exit` nearest to `p`.
fn on_exit((_, a, b): &Exit, p: (f32, f32)) -> (i32, i32) {
    ((p.0 as i32).clamp(a.0, b.0), (p.1 as i32).clamp(a.1, b.1))
}

/// Tell the desktop where to hand us the input. Returns the exits in use.
async fn set_barriers(portal: &InputCapture, session: &Session<InputCapture>, exits: &[Exit]) -> ashpd::Result<Vec<Exit>> {
    if exits.is_empty() {
        portal.disable(session, Default::default()).await?;
        return Ok(Vec::new());
    }
    let zones = portal.zones(session, Default::default()).await?.response()?;
    let mut used = exits.to_vec();
    for attempt in 0..2 {
        let list: Vec<Barrier> =
            used.iter().zip(1..).map(|(e, id)| Barrier::new(NonZeroU32::new(id).unwrap(), barrier_line(e))).collect();
        let failed = portal.set_pointer_barriers(session, &list, zones.zone_set(), Default::default()).await?.response()?;
        let failed: Vec<usize> = failed.failed_barriers().iter().map(|id| id.get() as usize - 1).collect();
        if failed.is_empty() {
            break;
        }
        log::debug!("screen edges refused (attempt {attempt}): {failed:?} of {used:?}, zones {:?}", zones.regions());
        if attempt == 1 {
            log::warn!("the desktop refuses {} of {} screen edges", failed.len(), used.len());
            break;
        }
        for i in failed {
            if let Some(w) = used.get(i).and_then(|e| whole_edge(e, zones.regions())) {
                used[i] = w;
            }
        }
    }
    portal.enable(session, Default::default()).await?;
    log::debug!("screen edges to other PCs: {used:?}");
    Ok(used)
}

/// Ends with `Ok` when DeskLink stops the capture.
async fn run_session(shared: &Arc<Shared>, cmds: &mut mpsc::UnboundedReceiver<Cmd>, exits: &mut Vec<Exit>) -> ashpd::Result<()> {
    // So the desktop knows who asks. Only works once per process, and only
    // with DeskLink installed.
    if let Ok(id) = crate::APP_ID.parse()
        && let Err(e) = ashpd::register_host_app(id).await
    {
        log::debug!("portal registration: {e}");
    }
    let portal = InputCapture::new().await?;
    let mut activated = portal.receive_activated().await?.fuse();
    let mut deactivated = portal.receive_deactivated().await?.fuse();
    let mut disabled = portal.receive_disabled().await?.fuse();
    let mut zones_changed = portal.receive_zones_changed().await?.fuse();
    // Takes until the user has answered; DeskLink may stop before that.
    let session = {
        let mut opening = std::pin::pin!(open_session(&portal).fuse());
        loop {
            select! {
                s = opening => break s?,
                c = cmds.next() => match c {
                    Some(Cmd::Exits(e)) => *exits = e,
                    Some(Cmd::Quit) | None => return Ok(()),
                    Some(_) => {}
                },
            }
        }
    };
    let stream = UnixStream::from(portal.connect_to_eis(&session, Default::default()).await?);
    let (ended_tx, mut ended) = mpsc::unbounded::<String>();
    {
        let shared = shared.clone();
        std::thread::Builder::new().name("dl-input".into()).spawn(move || {
            let why = read_input(&shared, stream).err().unwrap_or_else(|| "the desktop ended it".into());
            let _ = ended_tx.unbounded_send(why);
        })?;
    }
    let mut used = set_barriers(&portal, &session, exits).await?;
    log::info!("this PC's keyboard and mouse can move to other PCs");

    // The desktop's number for the capture in progress.
    let mut active: Option<u32> = None;
    // Where the cursor was when the core was asked, and until when it may take it.
    let mut asked = (0, 0);
    let mut unwanted = Box::pin(futures_util::future::Fuse::terminated());
    let mut placed = Box::pin(futures_util::future::Fuse::terminated());
    let give_back = async |id: Option<u32>, at: Option<(i32, i32)>| {
        let at = at.map(|p| (p.0 as f64, p.1 as f64));
        portal.release(&session, ReleaseOptions::default().set_activation_id(id).set_cursor_position(at)).await
    };
    loop {
        select! {
            c = cmds.next() => match c {
                Some(Cmd::Exits(e)) => {
                    if e != *exits {
                        *exits = e;
                        used = set_barriers(&portal, &session, exits).await?;
                    }
                }
                Some(Cmd::Release) => placed.set(FutureExt::fuse(async_io::Timer::after(PLACE_WAIT))),
                Some(Cmd::Place(p)) => {
                    placed.set(futures_util::future::Fuse::terminated());
                    if active.is_some() {
                        give_back(active.take(), Some(p)).await?;
                    } else {
                        crate::inject::set_cursor_pos(p);
                    }
                }
                Some(Cmd::Quit) | None => {
                    if active.is_some() {
                        let _ = give_back(active, None).await;
                    }
                    let _ = session.close().await;
                    return Ok(());
                }
            },
            // No position came: release anyway.
            _ = placed.as_mut() => {
                RELEASING.lock().unwrap_or_else(|e| e.into_inner()).take();
                if active.is_some() {
                    give_back(active.take(), None).await?;
                }
            },
            a = activated.next() => {
                let Some(a) = a else { return Err(ashpd::Error::NoResponse) };
                active = Some(a.activation_id().unwrap_or(0));
                let at = a.cursor_position().unwrap_or((0.0, 0.0));
                let exit = match a.barrier_id() {
                    Some(ActivatedBarrier::Barrier(id)) => used.get(id.get() as usize - 1),
                    _ => None,
                };
                // Unknown barrier: the exit closest to the cursor.
                let near = |e: &&Exit| {
                    let p = on_exit(e, at);
                    (p.0 as f32 - at.0).abs() + (p.1 as f32 - at.1).abs()
                };
                let Some(exit) = exit.or_else(|| used.iter().min_by(|a, b| near(a).total_cmp(&near(b)))) else {
                    give_back(active.take(), None).await?;
                    continue;
                };
                asked = on_exit(exit, at);
                crate::inject::note_position(asked);
                log::debug!("the cursor pushes against {:?} at {asked:?}", exit.0);
                shared.emit(CaptureEvent::CursorMoved { x: asked.0, y: asked.1 });
                unwanted.set(FutureExt::fuse(async_io::Timer::after(UNWANTED_AFTER)));
            },
            _ = unwanted.as_mut() => {
                if active.is_some() && !shared.grabbed.load(Acquire) && RELEASING.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
                    give_back(active.take(), Some(asked)).await?;
                }
            },
            d = deactivated.next() => {
                if d.is_none() { return Err(ashpd::Error::NoResponse) }
                active = None;
                if shared.grabbed.swap(false, AcqRel) {
                    shared.emit(CaptureEvent::GrabReleased(ReleaseReason::Desktop));
                }
            },
            d = disabled.next() => {
                if d.is_none() { return Err(ashpd::Error::NoResponse) }
                active = None;
                if shared.grabbed.swap(false, AcqRel) {
                    shared.emit(CaptureEvent::GrabReleased(ReleaseReason::Desktop));
                }
                // The screens changed, or the desktop locked: ask for the edges again.
                async_io::Timer::after(Duration::from_millis(500)).await;
                used = set_barriers(&portal, &session, exits).await?;
            },
            z = zones_changed.next() => {
                if z.is_none() { return Err(ashpd::Error::NoResponse) }
                used = set_barriers(&portal, &session, exits).await?;
            },
            why = ended.next() => {
                log::warn!("input from the desktop stopped: {}", why.unwrap_or_default());
                let _ = session.close().await;
                return Err(ashpd::Error::NoResponse);
            },
        }
    }
}

/// Reads the captured input until the desktop closes the connection.
fn read_input(shared: &Arc<Shared>, stream: UnixStream) -> Result<(), String> {
    let context = ei::Context::new(stream).map_err(|e| e.to_string())?;
    let (_connection, events) =
        context.handshake_blocking("DeskLink", ei::handshake::ContextType::Receiver).map_err(|e| e.to_string())?;
    let mut input = Input { shared: shared.clone(), modifiers: BTreeSet::new(), swallowed: BTreeSet::new(), motion: (0.0, 0.0), wheel: (0.0, 0.0) };
    for event in events {
        match event.map_err(|e| e.to_string())? {
            EiEvent::SeatAdded(e) => {
                e.seat.bind_capabilities(
                    DeviceCapability::Pointer | DeviceCapability::Keyboard | DeviceCapability::Scroll | DeviceCapability::Button,
                );
                let _ = context.flush();
            }
            EiEvent::Disconnected(e) => return Err(format!("{:?} {}", e.reason, e.explanation.unwrap_or_default())),
            EiEvent::DeviceStartEmulating(_) => input.reset(),
            EiEvent::PointerMotion(e) => input.moved(e.dx, e.dy),
            EiEvent::Button(e) => {
                if let Some(button) = keymap::button_from_code(e.button) {
                    input.forward(InputEvent::MouseButton { button, down: e.state == ei::button::ButtonState::Press });
                }
            }
            // Down is positive here, up on Windows. A notch is 120 in both.
            EiEvent::ScrollDiscrete(e) => input.scrolled(e.discrete_dx as f32, -e.discrete_dy as f32),
            // Touchpads: in pixels, 15 for a notch.
            EiEvent::ScrollDelta(e) => input.scrolled(e.dx * 8.0, -e.dy * 8.0),
            EiEvent::KeyboardKey(e) => input.key(e.key, e.state == ei::keyboard::KeyState::Press),
            _ => {}
        }
    }
    Ok(())
}

struct Input {
    shared: Arc<Shared>,
    modifiers: BTreeSet<Key>,
    /// Hotkeys held down: their release isn't forwarded either.
    swallowed: BTreeSet<Key>,
    /// Motion below a pixel, kept for the next event.
    motion: (f32, f32),
    wheel: (f32, f32),
}

/// Add to a sum and take the whole part out of it.
fn whole(sum: &mut f32, add: f32) -> i32 {
    *sum += add;
    let n = sum.trunc();
    *sum -= n;
    n as i32
}

impl Input {
    fn reset(&mut self) {
        self.modifiers.clear();
        self.swallowed.clear();
        (self.motion, self.wheel) = Default::default();
    }

    fn forward(&self, e: InputEvent) {
        if self.shared.grabbed.load(Acquire) {
            self.shared.emit(CaptureEvent::Input(e));
        }
    }

    fn moved(&mut self, dx: f32, dy: f32) {
        let (dx, dy) = (whole(&mut self.motion.0, dx), whole(&mut self.motion.1, dy));
        if (dx, dy) != (0, 0) {
            self.forward(InputEvent::MouseMove { dx, dy });
        }
    }

    fn scrolled(&mut self, dx: f32, dy: f32) {
        let (dx, dy) = (whole(&mut self.wheel.0, dx), whole(&mut self.wheel.1, dy));
        if (dx, dy) != (0, 0) {
            self.forward(InputEvent::Wheel { dx, dy });
        }
    }

    fn key(&mut self, code: u32, down: bool) {
        let Some(key) = keymap::from_evdev(code) else {
            log::debug!("unknown key code {code}");
            return;
        };
        if (0xE0..=0xE7).contains(&key.0) {
            if down {
                self.modifiers.insert(key);
            } else {
                self.modifiers.remove(&key);
            }
        }
        if !down && self.swallowed.remove(&key) {
            return;
        }
        if down && let Some(h) = self.hotkey(key) {
            self.swallowed.insert(key);
            if !h.release_grab {
                self.shared.emit(CaptureEvent::Hotkey(h.id));
            } else if self.shared.grabbed.swap(false, AcqRel) {
                release(&self.shared);
                self.shared.emit(CaptureEvent::GrabReleased(ReleaseReason::Hotkey(h.id)));
            }
            return;
        }
        self.forward(InputEvent::Key { key, down });
    }

    fn hotkey(&self, key: Key) -> Option<Hotkey> {
        let list = self.shared.hotkeys.lock().unwrap();
        list.iter().find(|h| h.key == key && h.modifiers.iter().copied().collect::<BTreeSet<_>>() == self.modifiers).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> (Input, Receiver<CaptureEvent>, mpsc::UnboundedReceiver<Cmd>) {
        let (tx, rx) = unbounded();
        let (cmds, cmds_rx) = mpsc::unbounded();
        let shared = Arc::new(Shared { tx, cmds, grabbed: AtomicBool::new(true), hotkeys: Mutex::default() });
        (Input { shared, modifiers: BTreeSet::new(), swallowed: BTreeSet::new(), motion: (0.0, 0.0), wheel: (0.0, 0.0) }, rx, cmds_rx)
    }

    #[test]
    fn slow_motion_adds_up() {
        let (mut i, rx, _c) = input();
        for _ in 0..10 {
            i.moved(0.25, -0.25);
        }
        let sum = rx.try_iter().fold((0, 0), |s, e| match e {
            CaptureEvent::Input(InputEvent::MouseMove { dx, dy }) => (s.0 + dx, s.1 + dy),
            e => panic!("{e:?}"),
        });
        assert_eq!(sum, (2, -2));
    }

    #[test]
    fn hotkeys_are_not_forwarded() {
        let (mut i, rx, _c) = input();
        // LCtrl+LAlt+V, then LCtrl+LAlt+Pause.
        let mods = vec![Key(0xE0), Key(0xE2)];
        *i.shared.hotkeys.lock().unwrap() = vec![
            Hotkey { id: 1, modifiers: mods.clone(), key: Key(0x48), release_grab: true },
            Hotkey { id: 2, modifiers: mods, key: Key(0x19), release_grab: false },
        ];
        i.key(47, true); // V alone is typed
        i.key(47, false);
        assert_eq!(rx.try_iter().count(), 2);
        i.key(29, true);
        i.key(56, true);
        assert_eq!(rx.try_iter().count(), 2);
        i.key(47, true);
        i.key(47, false);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [CaptureEvent::Hotkey(2)]);
        i.key(119, true);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [CaptureEvent::GrabReleased(ReleaseReason::Hotkey(1))]);
        // Nothing is forwarded after that.
        i.key(30, true);
        assert_eq!(rx.try_iter().count(), 0);
        assert!(!i.shared.grabbed.load(Acquire));
        RELEASING.lock().unwrap().take();
    }

    #[test]
    fn barriers_lie_outside_the_last_pixel() {
        assert_eq!(barrier_line(&(Edge::Left, (0, 30), (0, 900))), (0, 30, 0, 900));
        assert_eq!(barrier_line(&(Edge::Right, (1919, 0), (1919, 1079))), (1920, 0, 1920, 1079));
        assert_eq!(barrier_line(&(Edge::Top, (5, 0), (9, 0))), (5, 0, 9, 0));
        assert_eq!(barrier_line(&(Edge::Bottom, (0, 1079), (1919, 1079))), (0, 1080, 1919, 1080));
        assert_eq!(on_exit(&(Edge::Right, (1919, 0), (1919, 1079)), (1920.0, 500.7)), (1919, 500));
    }
}
