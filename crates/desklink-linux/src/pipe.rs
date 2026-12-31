//! Local sockets between DeskLink processes of this user: the settings window
//! reads the running DeskLink's log through one.

use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;

/// `$XDG_RUNTIME_DIR/desklink`: only this user can open it, and it goes away
/// at sign-out.
pub(crate) fn dir() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })));
    base.join("desklink")
}

pub fn path(name: &str) -> String {
    dir().join(format!("{name}.sock")).display().to_string()
}

/// Listen on socket `name`, replacing what a DeskLink that died left behind.
pub(crate) fn listen(name: &str) -> Result<UnixListener, String> {
    let path = path(name);
    let err = |e: std::io::Error| format!("{path}: {e}");
    std::fs::create_dir_all(dir()).map_err(err)?;
    if UnixStream::connect(&path).is_ok() {
        return Err(format!("{path} is in use"));
    }
    let _ = std::fs::remove_file(&path);
    UnixListener::bind(&path).map_err(err)
}

/// Serve socket `name` in the background: each client that connects gets its
/// own thread running `client` with the writing end.
pub fn serve(name: &str, client: impl Fn(UnixStream) + Send + Sync + 'static) -> Result<(), String> {
    let listener = listen(name)?;
    let client = Arc::new(client);
    std::thread::Builder::new()
        .name("dl-pipe".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let client = client.clone();
                let _ = std::thread::Builder::new().name("dl-pipe-client".into()).spawn(move || client(stream));
            }
        })
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Connect to socket `name` served by the running DeskLink, for reading.
pub fn connect(name: &str) -> std::io::Result<UnixStream> {
    UnixStream::connect(path(name))
}
