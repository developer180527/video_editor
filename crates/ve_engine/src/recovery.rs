//! Crash recovery: unsaved work left by a session that ended without saving
//! (a crash, a flat battery, iPadOS ending the app in the background, or
//! simply quitting) is found at the next start and offered back.
//!
//! In the app-data folder, per editing session:
//!
//! - `Autosave/<name>.<session>.veproj` — the project, as last autosaved;
//! - `Autosave/<name>.<session>.json` — what it was called and the file it
//!   was opened from, so a recovered project saves back to that file;
//! - `Autosave/<session>.lock` — locked while the session lives. The OS
//!   lets go of it however the app ends, so work whose lock can be taken is
//!   nobody's: another running editor's is never offered.

use std::any::Any;
use std::io::Read;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use ve_model::{MediaRef, SequenceId};
use ve_ports::{Location, Storage, StorageError};

pub(crate) const FOLDER: &str = "Autosave";
const PROJECT: &str = ".veproj";

/// What the project file itself does not say.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Meta {
    name: String,
    /// The file it was opened from or last saved to.
    file: Option<MediaRef>,
}

/// An editing session's claim on its autosave. Let go of on drop.
pub(crate) struct SessionLock(#[allow(dead_code)] Box<dyn Any + Send>);

/// Unsaved work found at start. While this lives, no other editor offers it.
pub struct Recoverable {
    /// What the project was called.
    pub name: String,
    /// The file it belongs to; `None` if it was never saved.
    pub file: Option<MediaRef>,
    /// When it was autosaved.
    pub saved: Option<SystemTime>,
    pub(crate) autosave: MediaRef,
    pub(crate) session: SequenceId,
    pub(crate) lock: SessionLock,
}

fn lock_ref(s: &dyn Storage, session: &str) -> Result<MediaRef, StorageError> {
    s.location(Location::AppData, &format!("{FOLDER}/{session}.lock"))
}

/// Claim `session`: `None` if a running editor has it.
pub(crate) fn lock(s: &dyn Storage, session: SequenceId) -> Option<SessionLock> {
    let r = lock_ref(s, &session.to_string()).ok()?;
    s.lock(&r).ok().flatten().map(SessionLock)
}

/// Let go of `session`, leaving no lock file behind.
pub(crate) fn unlock(s: &dyn Storage, session: SequenceId, lock: Option<SessionLock>) {
    if lock.is_some() {
        drop(lock); // first: Windows deletes no open file
        if let Ok(r) = lock_ref(s, &session.to_string()) {
            let _ = s.remove(&r);
        }
    }
}

fn meta_ref(autosave: &MediaRef) -> MediaRef {
    MediaRef(format!("{}.json", autosave.0.strip_suffix(PROJECT).unwrap_or(&autosave.0)))
}

/// Note beside `autosave` what it is an autosave of.
pub(crate) fn describe(s: &dyn Storage, autosave: &MediaRef, name: &str, file: Option<&MediaRef>) -> Result<(), StorageError> {
    let meta = Meta { name: name.into(), file: file.cloned() };
    s.write_atomic(&meta_ref(autosave), &serde_json::to_vec(&meta).unwrap_or_default())
}

/// Delete `autosave` and its note.
pub(crate) fn remove(s: &dyn Storage, autosave: &MediaRef) -> Result<(), StorageError> {
    s.remove(autosave)?;
    s.remove(&meta_ref(autosave))
}

/// Unsaved work no running editor owns, newest first.
pub(crate) fn find(s: &dyn Storage) -> Vec<Recoverable> {
    let mut found: Vec<Recoverable> = s
        .list(Location::AppData, FOLDER)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|l| {
            let file_name = s.display_name(&l.file);
            // A half-written temporary starts with a dot.
            let (name, session) = file_name.strip_suffix(PROJECT)?.rsplit_once('.')?;
            let id: SequenceId = serde_json::from_value(session.into()).ok()?;
            let lock = lock(s, id)?;
            // Without its note (an older version's autosave), by its name.
            let mut text = String::new();
            let meta = s
                .open_read(&meta_ref(&l.file))
                .ok()
                .and_then(|mut r| r.read_to_string(&mut text).ok())
                .and_then(|_| serde_json::from_str::<Meta>(&text).ok())
                .unwrap_or_else(|| Meta { name: name.into(), file: None });
            Some(Recoverable { name: meta.name, file: meta.file, saved: l.modified, autosave: l.file, session: id, lock })
        })
        .collect();
    found.sort_by_key(|r| std::cmp::Reverse(r.saved));
    found
}
