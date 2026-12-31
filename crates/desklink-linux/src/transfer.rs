//! Copying a peer's files into a folder. Notifications tell when it starts
//! and ends.

use crate::ui;
use desklink_core::files::{self, Conflicts, FileSource, Resolution};
use desklink_proto::{FileEntry, FileOffer};
use std::path::{Path, PathBuf};

pub struct CopyRequest {
    pub offer: FileOffer,
    pub source: Box<dyn FileSource + Send>,
    pub dest: PathBuf,
    pub peer_name: String,
    /// `None`: ask per file.
    pub conflict: Option<Resolution>,
    /// Limits in bytes, 0 = unlimited.
    pub max_file: u64,
    pub max_total: u64,
}

/// Blocking.
pub fn copy_with_dialog(req: CopyRequest) {
    let title = format!("DeskLink: files from {}", req.peer_name);
    let what = files::summary(&req.offer);
    if let Err(why) = files::check_limits(&req.offer, req.max_file, req.max_total) {
        log::warn!("copy refused: {why}");
        ui::show_error(&title, &format!("Not copied: {why}.\n\nChange the limits in the settings."));
        return;
    }
    log::info!("copying {what} from {} into {}", req.peer_name, req.dest.display());
    ui::notify(&title, &format!("Copying {what} into {}…", req.dest.display()));
    let mut conflicts: Box<dyn Conflicts> = match req.conflict {
        Some(r) => Box::new(files::Policy(r)),
        None => Box::new(Ask),
    };
    match files::download(&req.offer, &*req.source, &req.dest, &mut Unattended, &mut *conflicts) {
        Ok(_) => {
            log::info!("copied {what}");
            ui::notify(&title, &format!("Copied {what} into {}.", req.dest.display()));
        }
        Err(e) => {
            log::warn!("file copy failed: {e}");
            ui::show_error(&title, &format!("The copy stopped. Files already copied were kept; the unfinished one was removed.\n\n{e}"));
        }
    }
}

struct Ask;

impl Conflicts for Ask {
    fn resolve(&mut self, existing: &Path, incoming: &FileEntry) -> Option<Resolution> {
        Some(match ui::ask_conflict(existing, incoming.size) {
            ui::ConflictChoice::Replace => Resolution::Overwrite,
            ui::ConflictChoice::KeepBoth => Resolution::Rename,
            ui::ConflictChoice::Skip => Resolution::Skip,
        })
    }
}

pub(crate) struct Unattended;

impl files::Progress for Unattended {
    fn update(&mut self, _: u64, _: u64, _: &str) {}
    fn cancelled(&self) -> bool {
        false
    }
}
