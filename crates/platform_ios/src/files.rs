//! Files in the app's container, found again after it moves: iPadOS gives an
//! app a new container path with every update, so the absolute paths in
//! saved projects stop existing though the files are all there.

use platform_headless::FileStorage;
use std::io::Write;
use std::path::{Path, PathBuf};
use ve_model::MediaRef;
use ve_ports::*;

pub struct IosStorage {
    pub files: FileStorage,
    /// The container (`HOME`).
    pub home: PathBuf,
}

/// Picked media is kept here, in Documents.
const MEDIA: &str = "Documents/Media";

impl IosStorage {
    /// `r` where its file is now: as it says; in the container as it is
    /// today; or by name in Documents (media whose temporary copy iPadOS
    /// deleted, which the user has put back through the Files app).
    fn here(&self, r: &MediaRef) -> MediaRef {
        let Ok(p) = FileStorage::path_of(r) else { return r.clone() };
        if p.exists() {
            return r.clone();
        }
        let Some(inside) = in_container(&p) else { return r.clone() };
        let name = p.file_name().map(PathBuf::from).unwrap_or_default();
        let found = [inside.to_path_buf(), Path::new(MEDIA).join(&name), Path::new("Documents").join(&name)]
            .into_iter()
            .map(|rest| self.home.join(rest))
            .find(|p| p.exists());
        // Not there: today's path for what it would be, so writes land in
        // the container the app has, not one it had.
        let p = found.unwrap_or_else(|| self.home.join(inside));
        MediaRef(format!("file:{}", p.display()))
    }
}

/// The part of `p` inside an app container (…/Data/Application/<id>/…).
fn in_container(p: &Path) -> Option<&Path> {
    let mut before = p;
    while let Some(up) = before.parent() {
        if up.ends_with("Data/Application") {
            return p.strip_prefix(before).ok();
        }
        before = up;
    }
    None
}

impl Storage for IosStorage {
    fn make_ref(&self, picked: &str) -> Result<MediaRef, StorageError> {
        self.files.make_ref(picked)
    }
    fn resolve(&self, r: &MediaRef) -> Result<Resolved, StorageError> {
        self.files.resolve(&self.here(r))
    }
    fn resolve_new(&self, r: &MediaRef) -> Result<Resolved, StorageError> {
        self.files.resolve_new(&self.here(r))
    }
    fn open_read(&self, r: &MediaRef) -> Result<Box<dyn ReadSeek>, StorageError> {
        self.files.open_read(&self.here(r))
    }
    fn open_write(&self, r: &MediaRef) -> Result<Box<dyn Write + Send>, StorageError> {
        self.files.open_write(&self.here(r))
    }
    fn write_atomic(&self, r: &MediaRef, data: &[u8]) -> Result<(), StorageError> {
        self.files.write_atomic(&self.here(r), data)
    }
    fn remove(&self, r: &MediaRef) -> Result<(), StorageError> {
        self.files.remove(&self.here(r))
    }
    fn location(&self, loc: Location, name: &str) -> Result<MediaRef, StorageError> {
        self.files.location(loc, name)
    }
    fn beside(&self, r: &MediaRef, ext: &str) -> Option<MediaRef> {
        self.files.beside(&self.here(r), ext)
    }
    // (`lock` is the port's own: iPadOS runs one copy of the app.)
    fn list(&self, loc: Location, folder: &str) -> Result<Vec<Listed>, StorageError> {
        self.files.list(loc, folder)
    }
    fn display_name(&self, r: &MediaRef) -> String {
        self.files.display_name(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_found_after_the_container_moves() {
        let root = std::env::temp_dir().join(format!("ve-ios-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("Containers/Data/Application/NEW");
        std::fs::create_dir_all(home.join(MEDIA)).unwrap();
        std::fs::write(home.join(MEDIA).join("a.mov"), b"a").unwrap();
        std::fs::write(home.join("Documents/b.mov"), b"b").unwrap();
        let s = IosStorage { files: FileStorage::rooted(&home), home: home.clone() };
        let old = |rest: &str| MediaRef(format!("file:{}", root.join("Containers/Data/Application/OLD").join(rest).display()));
        let at = |rest: &str| s.resolve(&old(rest)).ok().and_then(|r| r.path);
        assert_eq!(at("Documents/Media/a.mov"), Some(home.join("Documents/Media/a.mov")), "the container moved");
        assert_eq!(at("tmp/org.ve-Inbox/a.mov"), Some(home.join("Documents/Media/a.mov")), "a lost temporary copy, kept in Media");
        assert_eq!(at("tmp/org.ve-Inbox/b.mov"), Some(home.join("Documents/b.mov")), "put back by hand");
        assert_eq!(at("Documents/none.mov"), None);
        assert!(s.resolve(&MediaRef("file:/elsewhere/a.mov".into())).is_err(), "only what was in a container");
        s.write_atomic(&old("Documents/p.veproj"), b"p").unwrap();
        assert!(home.join("Documents/p.veproj").exists(), "written where the app is now");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
