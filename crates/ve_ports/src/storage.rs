use std::any::Any;
use std::io::{Read, Seek, Write};
use std::path::PathBuf;
use thiserror::Error;
use ve_model::MediaRef;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("permission denied: {0}")]
    Denied(String),
    #[error("the reference is stale; ask the user to locate the file again")]
    Stale,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub trait ReadSeek: Read + Seek + Send {}
impl<T: Read + Seek + Send> ReadSeek for T {}

/// A media reference made usable. While it is alive the file may be read
/// (on iPadOS it holds the security scope open); drop it when done.
pub struct Resolved {
    /// A real path when one exists — the fast path for FFmpeg. `None` for
    /// media only reachable as a stream.
    pub path: Option<PathBuf>,
    pub guard: Box<dyn Any + Send>,
}

/// One file in a [`Storage::list`]ing.
pub struct Listed {
    pub file: MediaRef,
    pub modified: Option<std::time::SystemTime>,
}

/// Where well-known app data lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Location {
    /// Rebuildable: proxies, thumbnails, peak files. The OS may purge it.
    Cache,
    /// Autosaves, settings, layouts.
    AppData,
    /// Where the user's projects go by default.
    Documents,
}

/// Files, without paths. The model stores [`MediaRef`]s; only the storage
/// adapter knows whether one is a path, a bookmark or a URL.
pub trait Storage: Send + Sync {
    /// Turn something the user picked (a path, a document-picker URL) into a
    /// reference that survives restarts.
    fn make_ref(&self, picked: &str) -> Result<MediaRef, StorageError>;
    fn resolve(&self, r: &MediaRef) -> Result<Resolved, StorageError>;
    /// Make `r` writable as a new file (an export target): its folder exists,
    /// and on sandboxed platforms access is held while `Resolved` lives.
    fn resolve_new(&self, r: &MediaRef) -> Result<Resolved, StorageError>;
    fn open_read(&self, r: &MediaRef) -> Result<Box<dyn ReadSeek>, StorageError>;
    fn open_write(&self, r: &MediaRef) -> Result<Box<dyn Write + Send>, StorageError>;
    /// Replace `r` with `data` all at once: afterwards the file holds either
    /// the old contents or the new, never a mix or a truncated file, even if
    /// the app dies or the disk fills mid-write. For documents.
    ///
    /// The default is not atomic; adapters with real files override it.
    fn write_atomic(&self, r: &MediaRef, data: &[u8]) -> Result<(), StorageError> {
        let mut w = self.open_write(r)?;
        w.write_all(data)?;
        w.flush()?;
        Ok(())
    }
    /// Delete `r` if it exists.
    fn remove(&self, _r: &MediaRef) -> Result<(), StorageError> {
        Ok(())
    }
    /// A reference to `name` inside a well-known location.
    fn location(&self, loc: Location, name: &str) -> Result<MediaRef, StorageError>;
    /// The files (not folders) in `folder` of a well-known location. None
    /// when there is no such folder.
    fn list(&self, _loc: Location, _folder: &str) -> Result<Vec<Listed>, StorageError> {
        Ok(Vec::new())
    }
    /// A file beside `r`, called the same but for its extension: `ext`
    /// ("en.srt" beside "film.mp4" is "film.en.srt"). `None` where files
    /// have no neighbours.
    fn beside(&self, _r: &MediaRef, _ext: &str) -> Option<MediaRef> {
        None
    }
    /// Lock the file `r` (made if need be) against other running copies of
    /// the app, until the guard is dropped or the app ends — however it
    /// ends. `None`: another copy has it.
    ///
    /// The default always grants it, for platforms that run one copy.
    fn lock(&self, _r: &MediaRef) -> Result<Option<Box<dyn Any + Send>>, StorageError> {
        Ok(Some(Box::new(())))
    }
    /// What to show the user.
    fn display_name(&self, r: &MediaRef) -> String;
}
