//! The clipboard, through Wayland's data-control protocol (KDE and others,
//! not GNOME), on a dedicated thread.
//!
//! Files from a peer: Linux programs look into the clipboard on their own all
//! the time, so waiting for the paste (as on Windows) would start downloads
//! nobody asked for, or leave programs with an empty answer. Small copies are
//! downloaded when they arrive and then put on the clipboard as real files;
//! for larger ones a notification points to the paste hotkey.

use crate::{image, ui};
use crossbeam_channel::{Receiver, Sender, unbounded};
use desklink_core::files::{self, FileSource};
use desklink_proto::{ClipFormat, ClipItem, FileOffer};
use std::collections::HashMap;
use std::io::{PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat::WlSeat};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop, event_created_child};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self as device, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::{self as offer, ExtDataControlOfferV1},
    ext_data_control_source_v1::{self as source, ExtDataControlSourceV1},
};

pub type PeerId = usize;

/// Opens entry `index` of offer `offer` on `peer` at a byte offset (the network).
pub type Fetch = Arc<dyn Fn(PeerId, u64, u32, u64) -> Result<Box<dyn Read>, String> + Send + Sync>;

/// Copies up to this size are downloaded when they arrive.
const FETCH_AT_ONCE: u64 = 100 << 20;
/// How long a program may take to hand over what was copied in it.
const READ_WAIT: Duration = Duration::from_secs(3);

const TEXT: [&str; 5] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "STRING", "TEXT"];
const HTML: &str = "text/html";
const RTF: [&str; 2] = ["text/rtf", "application/rtf"];
const PNG: &str = "image/png";
const FILES: &str = "text/uri-list";
const GNOME_FILES: &str = "x-special/gnome-copied-files";
/// Set by password managers ("secret") on what clipboard tools shouldn't keep.
const PASSWORD: &str = "x-kde-passwordManagerHint";

#[derive(Clone, Debug)]
pub struct ClipboardOptions {
    pub text: bool,
    pub images: bool,
    pub files: bool,
    /// Limits for offered files in bytes (0 = unlimited).
    pub max_file_bytes: u64,
    pub max_total_bytes: u64,
    /// Windows only.
    pub virtual_files: bool,
    pub conflict: Option<files::Resolution>,
    pub max_bytes: usize,
    /// Skip content that password managers mark private.
    pub respect_private: bool,
}

pub enum ClipEvent {
    /// Our clipboard, read for `peer`. Empty `items` are never reported.
    /// `files`: copied files, as an offer plus the local path of each entry.
    Read { peer: PeerId, items: Vec<ClipItem>, files: Option<(FileOffer, Vec<Option<PathBuf>>)> },
}

enum Job {
    Read { peer: PeerId },
    Write { peer: PeerId, peer_name: String, items: Vec<ClipItem>, files: Option<FileOffer> },
    /// A peer's files are downloaded. `after`: the clipboard they belong to.
    Files { peer: PeerId, paths: Vec<PathBuf>, after: u32 },
    Quit,
}

pub struct ClipboardWorker {
    jobs: Sender<Job>,
    wake: PipeWriter,
    events: Receiver<ClipEvent>,
    thread: Option<JoinHandle<()>>,
}

impl ClipboardWorker {
    /// `fetch` downloads offered files from peers.
    pub fn start(opts: ClipboardOptions, fetch: Option<Fetch>) -> Result<ClipboardWorker, String> {
        let (jobs, jobs_rx) = unbounded();
        let (events_tx, events) = unbounded();
        let (wake_rx, wake) = std::io::pipe().map_err(|e| e.to_string())?;
        let (jobs_tx, wake_tx) = (jobs.clone(), wake.try_clone().map_err(|e| e.to_string())?);
        let thread = std::thread::Builder::new()
            .name("dl-clipboard".into())
            .spawn(move || {
                let result = Clipboard::open().and_then(|clipboard| {
                    let _ = std::fs::remove_dir_all(cache()); // leftovers of earlier runs
                    Worker { opts, clipboard, synced: HashMap::new(), events: events_tx, fetch, jobs: jobs_tx, wake: Arc::new(wake_tx) }
                        .run(&jobs_rx, wake_rx)
                });
                // Without a clipboard the keyboard and mouse still work.
                if let Err(e) = result {
                    log::warn!("the clipboard isn't shared: {e}");
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(ClipboardWorker { jobs, wake, events, thread: Some(thread) })
    }

    pub fn events(&self) -> &Receiver<ClipEvent> {
        &self.events
    }

    /// Read the clipboard for `peer` (reported as `ClipEvent::Read`) unless
    /// it is unchanged since we last exchanged clipboards with that peer.
    pub fn request_read(&self, peer: PeerId) {
        self.submit(Job::Read { peer });
    }

    /// Put `peer`'s clipboard on ours.
    pub fn write(&self, peer: PeerId, peer_name: &str, items: Vec<ClipItem>, files: Option<FileOffer>) {
        self.submit(Job::Write { peer, peer_name: peer_name.to_string(), items, files });
    }

    fn submit(&self, job: Job) {
        if self.jobs.send(job).is_ok() {
            let _ = (&self.wake).write_all(&[1]);
        }
    }
}

impl Drop for ClipboardWorker {
    fn drop(&mut self) {
        self.submit(Job::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// `~/.cache/desklink/incoming`: files from other PCs, until the next copy.
fn cache() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("desklink")
        .join("incoming")
}

/// What we put on the clipboard: the data for each type.
type Content = Vec<(String, Arc<Vec<u8>>)>;

#[derive(Default)]
struct State {
    /// Types of the offers announced and not yet dropped.
    offers: HashMap<ExtDataControlOfferV1, Vec<String>>,
    current: Option<ExtDataControlOfferV1>,
    /// Counts clipboard changes.
    seq: u32,
    own: Option<(ExtDataControlSourceV1, Content)>,
    gone: bool,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ExtDataControlManagerV1);

impl Dispatch<ExtDataControlDeviceV1, ()> for State {
    fn event(s: &mut Self, _: &ExtDataControlDeviceV1, e: device::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let drop_offer = |s: &mut Self, o: ExtDataControlOfferV1| {
            s.offers.remove(&o);
            o.destroy();
        };
        match e {
            device::Event::DataOffer { id } => {
                s.offers.insert(id, Vec::new());
            }
            device::Event::Selection { id } => {
                s.seq += 1;
                if let Some(old) = std::mem::replace(&mut s.current, id) {
                    drop_offer(s, old);
                }
            }
            // What is selected with the mouse; not shared.
            device::Event::PrimarySelection { id: Some(id) } => drop_offer(s, id),
            device::Event::Finished => s.gone = true,
            _ => {}
        }
    }

    event_created_child!(State, ExtDataControlDeviceV1, [
        device::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ())
    ]);
}

impl Dispatch<ExtDataControlOfferV1, ()> for State {
    fn event(s: &mut Self, o: &ExtDataControlOfferV1, e: offer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let offer::Event::Offer { mime_type } = e
            && let Some(types) = s.offers.get_mut(o)
        {
            types.push(mime_type);
        }
    }
}

impl Dispatch<ExtDataControlSourceV1, ()> for State {
    fn event(s: &mut Self, src: &ExtDataControlSourceV1, e: source::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let own = s.own.as_ref().filter(|o| o.0 == *src);
        match e {
            source::Event::Send { mime_type, fd } => {
                if let Some((_, data)) = own.and_then(|o| o.1.iter().find(|d| d.0 == mime_type)) {
                    let data = data.clone();
                    // The reader may be slow, or gone.
                    let _ = std::thread::Builder::new().name("dl-paste".into()).spawn(move || {
                        let _ = std::fs::File::from(fd).write_all(&data);
                    });
                }
            }
            source::Event::Cancelled => {
                if own.is_some() {
                    s.own = None;
                }
                src.destroy();
            }
            _ => {}
        }
    }
}

struct Clipboard {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    manager: ExtDataControlManagerV1,
    device: ExtDataControlDeviceV1,
}

impl Clipboard {
    fn open() -> Result<Clipboard, String> {
        let conn = Connection::connect_to_env().map_err(|e| format!("no Wayland desktop: {e}"))?;
        let (globals, queue) = registry_queue_init::<State>(&conn).map_err(|e| e.to_string())?;
        let qh = queue.handle();
        let manager: ExtDataControlManagerV1 =
            globals.bind(&qh, 1..=1, ()).map_err(|_| "this desktop doesn't let programs share it (no ext-data-control)")?;
        let seat: WlSeat = globals.bind(&qh, 1..=1, ()).map_err(|e| e.to_string())?;
        let device = manager.get_data_device(&seat, &qh, ());
        let mut c = Clipboard { conn, queue, state: State::default(), manager, device };
        c.sync()?;
        Ok(c)
    }

    /// Handle everything the desktop has told us so far.
    fn sync(&mut self) -> Result<(), String> {
        self.queue.roundtrip(&mut self.state).map(|_| ()).map_err(|e| e.to_string())
    }

    fn set(&mut self, content: Content) -> Result<(), String> {
        let src = self.manager.create_data_source(&self.queue.handle(), ());
        for (mime, _) in &content {
            src.offer(mime.clone());
        }
        self.device.set_selection(Some(&src));
        self.state.own = Some((src, content));
        self.sync()
    }

    fn types(&self) -> &[String] {
        self.state.current.as_ref().and_then(|o| self.state.offers.get(o)).map_or(&[], Vec::as_slice)
    }

    /// The first of `mimes` on offer.
    fn get(&self, mimes: &[&str], max: usize) -> Option<Vec<u8>> {
        let mime = mimes.iter().find(|m| self.types().iter().any(|t| t == *m))?;
        // Our own: asking ourselves would wait forever.
        if let Some((_, content)) = &self.state.own {
            return content.iter().find(|c| c.0 == *mime).map(|c| c.1.to_vec());
        }
        let (reader, writer) = std::io::pipe().ok()?;
        self.state.current.as_ref()?.receive(mime.to_string(), writer.as_fd());
        self.conn.flush().ok()?;
        drop(writer);
        match read_pipe(reader, max) {
            Ok(d) => Some(d),
            Err(e) => {
                log::warn!("reading {mime} from the clipboard: {e}");
                None
            }
        }
    }

    /// Wait for the desktop or for `wake`; false once the desktop is gone.
    fn wait(&mut self, wake: &mut PipeReader) -> bool {
        if self.queue.dispatch_pending(&mut self.state).is_err() || self.conn.flush().is_err() {
            return false;
        }
        let Some(guard) = self.queue.prepare_read() else { return true };
        let poll = |fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let mut fds = [poll(guard.connection_fd().as_raw_fd()), poll(wake.as_raw_fd())];
        unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if fds[0].revents != 0 {
            if guard.read().is_err() && self.conn.protocol_error().is_some() {
                return false;
            }
        } else {
            drop(guard);
        }
        if fds[1].revents != 0 {
            let _ = wake.read(&mut [0; 64]);
        }
        self.queue.dispatch_pending(&mut self.state).is_ok() && !self.state.gone && fds[0].revents & (libc::POLLHUP | libc::POLLERR) == 0
    }
}

fn read_pipe(mut r: PipeReader, max: usize) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + READ_WAIT;
    let mut out = Vec::new();
    let mut buf = vec![0; 64 << 10];
    loop {
        let left = deadline.saturating_duration_since(Instant::now()).as_millis() as i32;
        let mut fd = libc::pollfd { fd: r.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut fd, 1, left) } <= 0 {
            return Err("the program that has it doesn't answer".into());
        }
        match r.read(&mut buf).map_err(|e| e.to_string())? {
            0 => return Ok(out),
            n => out.extend(&buf[..n]),
        }
        if out.len() > max {
            return Err(format!("over the {} MB limit; not shared", max >> 20));
        }
    }
}

struct Worker {
    opts: ClipboardOptions,
    clipboard: Clipboard,
    /// Clipboard change count when we last exchanged with each peer: if
    /// unchanged, the peer already has this content.
    synced: HashMap<PeerId, u32>,
    events: Sender<ClipEvent>,
    fetch: Option<Fetch>,
    jobs: Sender<Job>,
    wake: Arc<PipeWriter>,
}

impl Worker {
    fn run(mut self, jobs: &Receiver<Job>, mut wake: PipeReader) -> Result<(), String> {
        while self.clipboard.wait(&mut wake) {
            while let Ok(job) = jobs.try_recv() {
                match job {
                    Job::Read { peer } => self.read_for(peer)?,
                    Job::Write { peer, peer_name, items, files } => self.write(peer, peer_name, &items, files)?,
                    Job::Files { peer, paths, after } => self.offer_files(peer, &paths, after)?,
                    Job::Quit => return Ok(()),
                }
            }
        }
        Err("the desktop closed the connection".into())
    }

    fn read_for(&mut self, peer: PeerId) -> Result<(), String> {
        self.clipboard.sync()?;
        let seq = self.clipboard.state.seq;
        if self.synced.insert(peer, seq) == Some(seq) {
            return Ok(());
        }
        if self.opts.respect_private && self.clipboard.get(&[PASSWORD], 1 << 10).is_some_and(|v| v.starts_with(b"secret")) {
            log::info!("clipboard content is marked private; not shared");
            return Ok(());
        }
        let items = self.read_items();
        // Files we got from a peer live on that one; don't offer them again.
        let files = if self.opts.files && self.clipboard.state.own.is_none() { self.read_files() } else { None };
        if !items.is_empty() || files.is_some() {
            let _ = self.events.send(ClipEvent::Read { peer, items, files });
        }
        Ok(())
    }

    fn read_items(&self) -> Vec<ClipItem> {
        let (c, max) = (&self.clipboard, self.opts.max_bytes);
        let mut items = Vec::new();
        let mut add = |format, data| items.push(ClipItem { format, data });
        // Copied files also come as text (their names): files only, then.
        if self.opts.text && !c.types().iter().any(|t| t == FILES) {
            if let Some(b) = c.get(&TEXT, max) {
                add(ClipFormat::Text, to_crlf(&String::from_utf8_lossy(&b)).into_bytes());
            }
            if let Some(b) = c.get(&[HTML], max) {
                add(ClipFormat::Html, windows_html(&html_text(&b)));
            }
            if let Some(b) = c.get(&RTF, max) {
                add(ClipFormat::Rtf, b);
            }
        }
        if self.opts.images
            && let Some(png) = c.get(&[PNG], max)
        {
            // Many Windows programs only paste DIBs.
            match image::decode_png(&png) {
                Ok(p) => add(ClipFormat::Dib, image::encode_dib(&p)),
                Err(e) => log::warn!("picture on the clipboard: {e}"),
            }
            add(ClipFormat::Png, png);
        }
        let total: usize = items.iter().map(|i| i.data.len()).sum();
        if total > max {
            // The DIB is by far the largest; the PNG has the same picture.
            items.retain(|i| i.format != ClipFormat::Dib);
        }
        items
    }

    fn read_files(&self) -> Option<(FileOffer, Vec<Option<PathBuf>>)> {
        let list = self.clipboard.get(&[FILES], 16 << 20)?;
        let roots = parse_uris(&String::from_utf8_lossy(&list));
        if roots.is_empty() {
            return None;
        }
        let (offer, paths) = files::build_offer(files::new_offer_id(), &roots);
        match files::check_limits(&offer, self.opts.max_file_bytes, self.opts.max_total_bytes) {
            Ok(()) => (!offer.entries.is_empty()).then_some((offer, paths)),
            Err(why) => {
                log::warn!("copied files not shared: {why}");
                None
            }
        }
    }

    fn write(&mut self, peer: PeerId, peer_name: String, items: &[ClipItem], files: Option<FileOffer>) -> Result<(), String> {
        let content = self.encode(items);
        if !content.is_empty() {
            self.clipboard.set(content)?;
        } else if files.is_some() {
            // Only files: nothing of the earlier copy may be pasted with them.
            self.clipboard.set(Content::new())?;
        }
        // This content came from `peer`: don't send it back.
        let seq = self.clipboard.state.seq;
        self.synced.insert(peer, seq);
        if let (Some(offer), Some(fetch)) = (files, self.fetch.clone()) {
            self.fetch_files(peer, peer_name, offer, fetch, seq);
        }
        Ok(())
    }

    fn encode(&self, items: &[ClipItem]) -> Content {
        let mut out = Content::new();
        let mut add = |mimes: &[&str], data: Vec<u8>| {
            let data = Arc::new(data);
            out.extend(mimes.iter().map(|m| (m.to_string(), data.clone())));
        };
        let has_png = items.iter().any(|i| i.format == ClipFormat::Png);
        for i in items {
            match i.format {
                ClipFormat::Text if self.opts.text => add(&TEXT, String::from_utf8_lossy(&i.data).replace("\r\n", "\n").into_bytes()),
                ClipFormat::Html if self.opts.text => add(&[HTML], plain_html(&i.data).into_bytes()),
                ClipFormat::Rtf if self.opts.text => add(&RTF, i.data.clone()),
                ClipFormat::Png if self.opts.images => add(&[PNG], i.data.clone()),
                ClipFormat::Dib if self.opts.images && !has_png => match image::decode_dib(&i.data).and_then(|p| image::encode_png(&p)) {
                    Ok(png) => add(&[PNG], png),
                    Err(e) => log::warn!("picture from the other PC: {e}"),
                },
                _ => {}
            }
        }
        out
    }

    /// Download a peer's files, then hand them to `offer_files`.
    fn fetch_files(&self, peer: PeerId, peer_name: String, offer: FileOffer, fetch: Fetch, after: u32) {
        let title = format!("DeskLink: files from {peer_name}");
        let what = files::summary(&offer);
        if let Err(why) = files::check_limits(&offer, self.opts.max_file_bytes, self.opts.max_total_bytes) {
            log::warn!("files not taken: {why}");
            return;
        }
        if offer.total_bytes() > FETCH_AT_ONCE {
            log::info!("{what} from {peer_name}: too large to download ahead, waiting for the paste hotkey");
            ui::notify(&title, &format!("{what}: press the paste hotkey (LCtrl+LAlt+V) on the other PC's keyboard to copy them here."));
            return;
        }
        let (jobs, wake) = (self.jobs.clone(), self.wake.clone());
        let _ = std::thread::Builder::new().name("dl-fetch".into()).spawn(move || {
            // A folder per copy: a program may still read the previous one.
            let dest = cache().join(offer.id.to_string());
            let source = NetSource { fetch, peer, offer: offer.id };
            let result = std::fs::create_dir_all(&dest).map_err(|e| e.to_string()).and_then(|_| {
                files::download(&offer, &source, &dest, &mut crate::transfer::Unattended, &mut files::Policy(files::Resolution::Rename))
                    .map_err(|e| e.to_string())
            });
            match result {
                Ok(paths) => {
                    log::info!("{what} from {peer_name} ready to paste");
                    if jobs.send(Job::Files { peer, paths, after }).is_ok() {
                        let _ = (&*wake).write_all(&[1]);
                    }
                }
                Err(e) => {
                    log::warn!("files from {peer_name}: {e}");
                    let _ = std::fs::remove_dir_all(&dest);
                    ui::notify(&title, &format!("Not copied: {e}"));
                }
            }
        });
    }

    fn offer_files(&mut self, peer: PeerId, paths: &[PathBuf], after: u32) -> Result<(), String> {
        self.clipboard.sync()?;
        let ours = paths.first().and_then(|p| p.parent());
        if self.clipboard.state.seq != after {
            log::info!("something else was copied meanwhile; the files are dropped");
            if let Some(dir) = ours {
                let _ = std::fs::remove_dir_all(dir);
            }
            return Ok(());
        }
        let uris: Vec<String> = paths.iter().map(|p| file_uri(p)).collect();
        let mut content = self.clipboard.state.own.take().map(|o| o.1).unwrap_or_default();
        content.push((FILES.into(), Arc::new((uris.join("\r\n") + "\r\n").into_bytes())));
        content.push((GNOME_FILES.into(), Arc::new(format!("copy\n{}", uris.join("\n")).into_bytes())));
        self.clipboard.set(content)?;
        self.synced.insert(peer, self.clipboard.state.seq);
        // Earlier copies are off the clipboard now.
        for old in std::fs::read_dir(cache()).into_iter().flatten().flatten() {
            if Some(old.path().as_path()) != ours {
                let _ = std::fs::remove_dir_all(old.path());
            }
        }
        Ok(())
    }
}

struct NetSource {
    fetch: Fetch,
    peer: PeerId,
    offer: u64,
}

impl FileSource for NetSource {
    fn open(&self, index: u32) -> Result<Box<dyn Read>, String> {
        (self.fetch)(self.peer, self.offer, index, 0)
    }
}

/// Copy text and serve it until something else is copied (or we exit).
pub(crate) fn copy_text(text: &str) -> bool {
    let data = Arc::new(text.replace("\r\n", "\n").into_bytes());
    let result = Clipboard::open().and_then(|mut c| {
        c.set(TEXT.iter().map(|m| (m.to_string(), data.clone())).collect())?;
        let (mut never, keep) = std::io::pipe().map_err(|e| e.to_string())?;
        let _ = std::thread::Builder::new().name("dl-copy".into()).spawn(move || {
            let _keep = keep;
            while c.state.own.is_some() && c.wait(&mut never) {}
        });
        Ok(())
    });
    result.inspect_err(|e| log::warn!("copy: {e}")).is_ok()
}

fn to_crlf(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\n', "\r\n")
}

/// Windows' "HTML Format" says where the page and the copied part of it are.
fn plain_html(data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data);
    let offset = |name: &str| -> Option<usize> {
        let line = text.lines().take_while(|l| !l.trim_start().starts_with('<')).find_map(|l| l.strip_prefix(name))?;
        line.trim().parse().ok()
    };
    let part = |from: &str, to: &str| data.get(offset(from)?..offset(to)?).filter(|p| !p.is_empty());
    let html = part("StartHTML:", "EndHTML:").or_else(|| part("StartFragment:", "EndFragment:"));
    let html = html.map(String::from_utf8_lossy).unwrap_or(text);
    // Without this some programs guess an old character set.
    format!("<meta http-equiv=\"content-type\" content=\"text/html; charset=utf-8\">{}", html.trim_end_matches('\0'))
}

/// Firefox offers HTML as UTF-16.
fn html_text(data: &[u8]) -> String {
    match data {
        [0xFF, 0xFE, rest @ ..] => {
            String::from_utf16_lossy(&rest.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>())
        }
        _ => String::from_utf8_lossy(data).into_owned(),
    }
}

fn windows_html(html: &str) -> Vec<u8> {
    const START: &str = "<html><body>\r\n<!--StartFragment-->";
    const END: &str = "<!--EndFragment-->\r\n</body></html>";
    let header = |a: usize, b: usize, c: usize, d: usize| {
        format!("Version:0.9\r\nStartHTML:{a:010}\r\nEndHTML:{b:010}\r\nStartFragment:{c:010}\r\nEndFragment:{d:010}\r\n")
    };
    let page = header(0, 0, 0, 0).len();
    let fragment = page + START.len();
    let end = fragment + html.len();
    format!("{}{START}{html}{END}", header(page, end + END.len(), fragment, end)).into_bytes()
}

/// The local files of a `text/uri-list`.
fn parse_uris(list: &str) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    list.lines()
        .filter_map(|l| {
            let rest = l.trim().strip_prefix("file://")?;
            let path = &rest.as_bytes()[rest.find('/')?..]; // after an optional host name
            let mut out = Vec::with_capacity(path.len());
            let mut i = 0;
            while i < path.len() {
                let hex = (path[i] == b'%')
                    .then(|| path.get(i + 1..i + 3))
                    .flatten()
                    .and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
                out.push(hex.unwrap_or(path[i]));
                i += if hex.is_some() { 3 } else { 1 };
            }
            Some(PathBuf::from(std::ffi::OsString::from_vec(out)))
        })
        .collect()
}

fn file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut out = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uris_round_trip() {
        for p in ["/home/me/a b.txt", "/tmp/100% ünï#?.md", "/x/日本"] {
            assert_eq!(parse_uris(&file_uri(Path::new(p))), [PathBuf::from(p)]);
        }
        let list = "# comment\r\nfile:///a\r\nhttps://example.com/b\r\nfile://host/c%20d\r\nfile:///bad%zz%2\r\n";
        assert_eq!(parse_uris(list), [PathBuf::from("/a"), "/c d".into(), "/bad%zz%2".into()]);
    }

    #[test]
    fn html_survives_windows() {
        let html = "<b>grüße</b>";
        let win = windows_html(html);
        let text = String::from_utf8(win.clone()).unwrap();
        let at = |n: &str| text.lines().find_map(|l| l.strip_prefix(n)).unwrap().parse::<usize>().unwrap();
        assert_eq!(&win[at("StartFragment:")..at("EndFragment:")], html.as_bytes());
        assert!(win[at("StartHTML:")..].starts_with(b"<html>") && at("EndHTML:") == win.len());
        assert!(plain_html(&win).contains(html));
        assert!(!plain_html(&win).contains("StartHTML"));
        assert!(plain_html(b"<i>x</i>").ends_with("<i>x</i>"));
    }

    #[test]
    fn line_ends() {
        assert_eq!(to_crlf("a\nb\r\nc"), "a\r\nb\r\nc");
    }
}
