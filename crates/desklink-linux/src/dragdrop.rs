//! Dragging files from one PC to another isn't possible on Wayland (a program
//! can't see or start drags outside its own windows). Copy and paste works.

use crate::clipboard::{Fetch, PeerId};
use crossbeam_channel::{Receiver, never};
use desklink_core::files::Resolution;
use desklink_proto::FileOffer;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

pub struct DragCatcher {
    results: Receiver<Option<Vec<PathBuf>>>,
}

impl DragCatcher {
    pub fn start() -> Result<DragCatcher, String> {
        Ok(DragCatcher { results: never() })
    }

    pub fn begin(&self, _timeout: Duration) {}

    pub fn results(&self) -> &Receiver<Option<Vec<PathBuf>>> {
        &self.results
    }
}

pub struct DragOptions {
    pub peer: PeerId,
    pub peer_name: String,
    pub fetch: Fetch,
    pub conflict: Option<Resolution>,
    pub max_file: u64,
    pub max_total: u64,
}

pub fn start_drag(_offer: FileOffer, opts: DragOptions) -> Arc<AtomicBool> {
    log::info!("{} drags files here: not possible on Linux, copy and paste them instead", opts.peer_name);
    Arc::default()
}
