//! iPadOS hands picked files over as copies in the app's temporary folder,
//! which it empties when it likes (when the app quits, when space is short):
//! a project then points at media that is gone. So what is picked is moved
//! into Documents at once — on the same disk, so it costs nothing — where it
//! stays, and where the Files app shows it.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Move `picked` into `dir`, and say where it is now. A file already there
/// under that name with the same contents is used instead (and the copy
/// dropped): picking something out of the app's own folder, or twice, makes
/// no second one. `picked` itself when it cannot be moved.
pub fn keep(picked: &Path, dir: &Path) -> PathBuf {
    let Some(name) = picked.file_name() else { return picked.into() };
    if picked.starts_with(dir) || std::fs::create_dir_all(dir).is_err() {
        return picked.into();
    }
    let name = Path::new(name);
    let stem = name.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let ext = name.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    for n in 1.. {
        let to = dir.join(if n == 1 { format!("{stem}{ext}") } else { format!("{stem} {n}{ext}") });
        if !to.exists() {
            return if std::fs::rename(picked, &to).is_ok() { to } else { picked.into() };
        }
        if same(picked, &to).unwrap_or(false) {
            let _ = std::fs::remove_file(picked);
            return to;
        }
    }
    picked.into()
}

/// Whether two files are the same: whole when small (projects); by size and
/// samples from end to end when large (media), which reading through would
/// take seconds.
fn same(a: &Path, b: &Path) -> std::io::Result<bool> {
    const WHOLE: u64 = 16 << 20;
    const SAMPLE: usize = 64 << 10;
    let (mut a, mut b) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
    let len = a.metadata()?.len();
    if len != b.metadata()?.len() {
        return Ok(false);
    }
    let starts: Vec<u64> = if len <= WHOLE {
        (0..len.div_ceil(SAMPLE as u64)).map(|i| i * SAMPLE as u64).collect()
    } else {
        (0..32).map(|i| (len - SAMPLE as u64) * i / 31).collect()
    };
    let (mut x, mut y) = (Vec::new(), Vec::new());
    for at in starts {
        for (f, buf) in [(&mut a, &mut x), (&mut b, &mut y)] {
            buf.clear();
            f.seek(SeekFrom::Start(at))?;
            f.take(SAMPLE as u64).read_to_end(buf)?;
        }
        if x != y {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picked_files_move_in_once_and_never_overwrite() {
        let root = std::env::temp_dir().join(format!("ve-inbox-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (inbox, media) = (root.join("tmp/Inbox"), root.join("Documents/Media"));
        std::fs::create_dir_all(&inbox).unwrap();
        let pick = |name: &str, what: &[u8]| {
            let p = inbox.join(name);
            std::fs::write(&p, what).unwrap();
            keep(&p, &media)
        };
        let first = pick("A | film.mp4", b"one");
        assert_eq!(first, media.join("A | film.mp4"));
        assert!(!inbox.join("A | film.mp4").exists(), "moved, not copied");
        // The same again: the one already there. Another by that name: beside it.
        assert_eq!(pick("A | film.mp4", b"one"), first);
        assert_eq!(pick("A | film.mp4", b"two"), media.join("A | film 2.mp4"));
        assert_eq!(std::fs::read(&first).unwrap(), b"one", "never overwritten");
        assert!(std::fs::read_dir(&inbox).unwrap().next().is_none(), "nothing left behind");
        // Large files are told apart by samples: a change anywhere sampled.
        let mut big = vec![7u8; 17 << 20];
        let kept = pick("big.mov", &big);
        assert_eq!(pick("big.mov", &big), kept);
        *big.last_mut().unwrap() = 8;
        assert_eq!(pick("big.mov", &big), media.join("big 2.mov"));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
