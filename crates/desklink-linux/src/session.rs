//! Sign-out, sleep and screen changes.

use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use futures_util::StreamExt;
use std::sync::{Mutex, Once};
use std::time::Duration;

/// How long sleep or exit waits for the goodbye to other PCs.
const ACK_WAIT: Duration = Duration::from_millis(1500);

pub enum SessionEvent {
    /// Sign-out or shutdown (Windows only: here that is a `Quit`).
    EndSession { logoff: bool, ack: Sender<()> },
    EndCancelled,
    Suspend { ack: Sender<()> },
    Resume,
    DisplayChanged,
    /// Ctrl+C, or the desktop ends (SIGTERM): exit after `ack`.
    Quit { ack: Sender<()> },
}

/// Where the watching threads (one set per process) report to.
static TX: Mutex<Option<Sender<SessionEvent>>> = Mutex::new(None);
static THREADS: Once = Once::new();

pub struct SessionWatcher {
    rx: Receiver<SessionEvent>,
}

impl SessionWatcher {
    pub fn start() -> Result<SessionWatcher, String> {
        let (tx, rx) = unbounded();
        *TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        THREADS.call_once(|| {
            spawn("dl-signals", watch_signals);
            spawn("dl-sleep", watch_sleep);
            spawn("dl-screens", watch_screens);
        });
        Ok(SessionWatcher { rx })
    }

    pub fn events(&self) -> &Receiver<SessionEvent> {
        &self.rx
    }
}

fn spawn(name: &'static str, body: fn() -> Result<(), String>) {
    let _ = std::thread::Builder::new().name(name.into()).spawn(move || {
        if let Err(e) = body() {
            log::warn!("{name}: {e}");
        }
    });
}

fn send(e: SessionEvent) -> bool {
    let tx = TX.lock().unwrap_or_else(|e| e.into_inner()).clone();
    tx.is_some_and(|tx| tx.send(e).is_ok())
}

fn send_and_wait(make: impl FnOnce(Sender<()>) -> SessionEvent) {
    let (ack, done) = bounded(1);
    if send(make(ack)) {
        let _ = done.recv_timeout(ACK_WAIT);
    }
}

fn watch_signals() -> Result<(), String> {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    let mut signals = signal_hook::iterator::Signals::new([SIGHUP, SIGINT, SIGTERM]).map_err(|e| e.to_string())?;
    for _ in signals.forever() {
        send_and_wait(|ack| SessionEvent::Quit { ack });
        // Asked twice, or the main loop hangs: go.
        signal_hook::flag::register_conditional_shutdown(SIGINT, 1, std::sync::Arc::new(true.into())).ok();
        signal_hook::flag::register_conditional_shutdown(SIGTERM, 1, std::sync::Arc::new(true.into())).ok();
    }
    Ok(())
}

fn watch_sleep() -> Result<(), String> {
    let run = async {
        let bus = zbus::Connection::system().await?;
        let login = zbus::Proxy::new(&bus, "org.freedesktop.login1", "/org/freedesktop/login1", "org.freedesktop.login1.Manager").await?;
        // While we hold this, sleep waits for the goodbye (a few seconds at most).
        let delay = async || login.call::<_, _, zbus::OwnedFd>("Inhibit", &("sleep", "DeskLink", "Tell the other PCs", "delay")).await.ok();
        let mut lock = delay().await;
        let mut signals = login.receive_signal("PrepareForSleep").await?;
        while let Some(msg) = signals.next().await {
            if msg.body().deserialize::<bool>()? {
                send_and_wait(|ack| SessionEvent::Suspend { ack });
                drop(lock.take());
            } else {
                lock = delay().await;
                send(SessionEvent::Resume);
            }
        }
        zbus::Result::Ok(())
    };
    async_io::block_on(run).map_err(|e| e.to_string())
}

fn watch_screens() -> Result<(), String> {
    let (tx, rx) = unbounded();
    let _ = std::thread::Builder::new().name("dl-screens-check".into()).spawn(move || {
        let mut known = crate::display::monitors();
        while rx.recv().is_ok() {
            // A change comes as many small ones.
            while rx.recv_timeout(Duration::from_millis(400)).is_ok() {}
            let now = crate::display::monitors();
            if now != known {
                known = now;
                send(SessionEvent::DisplayChanged);
            }
        }
    });
    crate::display::watch(move || {
        let _ = tx.send(());
    })
}
