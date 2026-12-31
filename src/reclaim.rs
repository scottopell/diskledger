//! Live APFS private allocation for one independently selected row.

use crate::kstat::{private_file_at, PrivateFile};
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File};
use std::io;
use std::os::fd::{FromRawFd, IntoRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Count a regular file once only if every hard link is inside this selection.
/// `excluded` contains absolute nested roots to prune before opening them.
/// An error invalidates the entire row; no partial total is returned.
pub fn estimate(path: &Path, excluded: &[PathBuf]) -> io::Result<u64> {
    // A trailing slash would make lstat follow a final directory symlink.
    let path = path.components().as_path();
    let meta = fs::symlink_metadata(path)?;
    let device = meta.dev() as libc::dev_t;
    let name = CString::new(path.as_os_str().as_bytes())?;
    if meta.is_file() {
        let file = private_file_at(libc::AT_FDCWD, &name, device, meta.ino())?;
        if u64::from(file.links) != meta.nlink() {
            return Err(changed());
        }
        return Ok(if file.links == 1 { file.bytes } else { 0 });
    }
    if !meta.is_dir() {
        return Ok(0);
    }

    let root = Directory::open(libc::AT_FDCWD, &name, device, meta.ino())?;
    let excluded: HashSet<&Path> = excluded.iter().map(PathBuf::as_path).collect();
    let mut stack = vec![root];
    let mut prefix = path.to_owned();
    let mut total = Total::default();
    while let Some(dir) = stack.last_mut() {
        let parent = dir.fd;
        let Some((kind, inode, name)) = dir.next()? else {
            dir.check_unchanged()?;
            stack.pop();
            if !excluded.is_empty() {
                prefix.pop();
            }
            continue;
        };
        if !excluded.is_empty() {
            prefix.push(OsStr::from_bytes(name.to_bytes()));
            if excluded.contains(prefix.as_path()) {
                prefix.pop();
                continue;
            }
        }
        match classify(parent, name, device, inode, kind)? {
            Kind::Directory => {
                let child = Directory::open(parent, name, device, inode)?;
                stack.push(child);
                continue;
            }
            Kind::File => total.record(inode, private_file_at(parent, name, device, inode)?)?,
            Kind::Skip => {}
        }
        if !excluded.is_empty() {
            prefix.pop();
        }
    }
    Ok(total.bytes)
}

enum Kind {
    Directory,
    File,
    Skip,
}

fn classify(parent: RawFd, name: &CStr, device: libc::dev_t, inode: u64, kind: u8) -> io::Result<Kind> {
    match kind {
        // A normal file needs just one lookup, in private_file_at.
        libc::DT_REG => return Ok(Kind::File),
        libc::DT_DIR | libc::DT_UNKNOWN => {}
        _ => return Ok(Kind::Skip),
    }
    // Reject mount points before opening directories, and classify entries
    // for which readdir didn't supply a type.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(parent, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if st.st_dev != device {
        return Ok(Kind::Skip);
    }
    let mode = st.st_mode & libc::S_IFMT;
    if st.st_ino != inode || (kind == libc::DT_DIR && mode != libc::S_IFDIR) {
        return Err(changed());
    }
    Ok(match mode {
        libc::S_IFDIR => Kind::Directory,
        libc::S_IFREG => Kind::File,
        _ => Kind::Skip,
    })
}

fn changed() -> io::Error {
    io::Error::other("entry changed during reclaimable estimate")
}

#[derive(Default)]
struct Total {
    bytes: u64,
    // Only multi-link files need bookkeeping. Device is fixed for this walk.
    links: HashMap<u64, (PrivateFile, u32)>,
}

impl Total {
    fn record(&mut self, inode: u64, file: PrivateFile) -> io::Result<()> {
        if file.links == 1 {
            if self.links.contains_key(&inode) {
                return Err(changed());
            }
        } else {
            let (first, seen) = self.links.entry(inode).or_insert((file, 0));
            if file != *first || *seen >= file.links {
                return Err(changed());
            }
            *seen += 1;
            if *seen < file.links {
                return Ok(()); // at least one other name still unaccounted for
            }
        }
        self.bytes =
            self.bytes.checked_add(file.bytes).ok_or_else(|| io::Error::other("private byte count overflow"))?;
        Ok(())
    }
}

// Keep one descriptor per depth, not one path per pending entry. No component
// below the selection is resolved again through a potentially replaced path.
struct Directory {
    stream: *mut libc::DIR,
    fd: RawFd,
    mtime: (i64, i64),
}

impl Directory {
    fn open(parent: RawFd, name: &CStr, device: libc::dev_t, inode: u64) -> io::Result<Self> {
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let fd = unsafe { libc::openat(parent, name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // File owns the descriptor until fdopendir successfully takes it.
        let file = unsafe { File::from_raw_fd(fd) };
        let meta = file.metadata()?;
        if meta.dev() as libc::dev_t != device || meta.ino() != inode {
            return Err(changed());
        }
        let stream = unsafe { libc::fdopendir(fd) };
        if stream.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { stream, fd: file.into_raw_fd(), mtime: (meta.mtime(), meta.mtime_nsec()) })
    }

    // If names changed while readdir was running, the link counts collected
    // for this row may include duplicate or missing entries.
    fn check_unchanged(&self) -> io::Result<()> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(self.fd, &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if self.mtime != (st.st_mtime, st.st_mtime_nsec) {
            return Err(changed());
        }
        Ok(())
    }

    fn next(&mut self) -> io::Result<Option<(u8, u64, &CStr)>> {
        loop {
            // readdir uses NULL for both EOF and errors. Its storage is valid
            // until the next call on this stream, covered by the mutable borrow.
            unsafe {
                *libc::__error() = 0;
                let entry = libc::readdir(self.stream);
                if entry.is_null() {
                    return if *libc::__error() == 0 { Ok(None) } else { Err(io::Error::last_os_error()) };
                }
                let name = CStr::from_ptr(std::ptr::addr_of!((*entry).d_name).cast());
                if !matches!(name.to_bytes(), b"." | b"..") {
                    return Ok(Some(((*entry).d_type, (*entry).d_ino, name)));
                }
            }
        }
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        unsafe { libc::closedir(self.stream) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "diskledger-reclaim-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write(path: &Path, bytes: usize) {
        let mut file = File::create(path).unwrap();
        file.write_all(&vec![0x5a; bytes]).unwrap();
        file.sync_all().unwrap();
    }

    #[test]
    fn hard_links_count_once_only_when_all_names_selected() {
        let t = Scratch::new();
        let row = t.0.join("row");
        let nested = row.join("deep/monitored");
        fs::create_dir_all(&nested).unwrap();
        let file = row.join("file");
        write(&file, 65536);
        assert_eq!(estimate(&file, &[]).unwrap(), 65536);
        fs::hard_link(&file, nested.join("second")).unwrap();
        write(&nested.join("other"), 32768);
        write(&row.join("deep/monitored-sibling"), 16384);
        assert_eq!(estimate(&file, &[]).unwrap(), 0);
        assert_eq!(estimate(&nested, &[]).unwrap(), 32768);
        assert_eq!(estimate(&row, &[]).unwrap(), 65536 + 32768 + 16384);
        assert_eq!(estimate(&row, &[nested]).unwrap(), 16384);
        fs::hard_link(&file, t.0.join("outside")).unwrap();
        assert_eq!(estimate(&row, &[]).unwrap(), 32768 + 16384);
    }

    #[test]
    fn clones_only_count_private_extents_after_partial_overwrite() {
        let t = Scratch::new();
        let a = t.0.join("a");
        let b = t.0.join("b");
        write(&a, 4 << 20);
        let src = CString::new(a.as_os_str().as_bytes()).unwrap();
        let dst = CString::new(b.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), 0) }, 0);
        assert_eq!(estimate(&a, &[]).unwrap(), 0);
        assert_eq!(estimate(&t.0, &[]).unwrap(), 0);
        let mut file = File::options().write(true).open(&b).unwrap();
        file.write_all(&vec![0x33; 65536]).unwrap();
        file.sync_all().unwrap();
        assert_eq!(estimate(&a, &[]).unwrap(), 65536);
        assert_eq!(estimate(&b, &[]).unwrap(), 65536);
        assert_eq!(estimate(&t.0, &[]).unwrap(), 2 * 65536);
    }

    #[test]
    fn skips_symlinks_even_for_a_selected_directory_link() {
        let t = Scratch::new();
        let row = t.0.join("row");
        fs::create_dir(&row).unwrap();
        write(&t.0.join("outside"), 65536);
        symlink("../outside", row.join("file")).unwrap();
        symlink("..", row.join("cycle")).unwrap();
        symlink("missing", row.join("broken")).unwrap();
        assert_eq!(estimate(&row, &[]).unwrap(), 0);
        assert_eq!(estimate(&row.join("cycle/"), &[]).unwrap(), 0);
        assert_eq!(estimate(&row.join("file"), &[]).unwrap(), 0);
        assert_eq!(estimate(&row.join("missing"), &[]).unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn unreadable_child_invalidates_row_unless_pruned() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let t = Scratch::new();
        let child = t.0.join("child");
        fs::create_dir(&child).unwrap();
        write(&t.0.join("readable"), 65536);
        write(&child.join("inside"), 16384);
        fs::set_permissions(&child, fs::Permissions::from_mode(0o000)).unwrap();
        let all = estimate(&t.0, &[]);
        let pruned = estimate(&t.0, std::slice::from_ref(&child));
        fs::set_permissions(&child, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(all.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(pruned.unwrap(), 65536);
    }

    #[test]
    fn rejects_missing_file_attributes_and_stale_identity() {
        let t = Scratch::new();
        let dir = File::open(&t.0).unwrap();
        let meta = dir.metadata().unwrap();
        let device = meta.dev() as libc::dev_t;
        let parent = dir.as_raw_fd();
        // A directory cannot supply the requested file attribute group.
        let err = private_file_at(parent, c".", device, meta.ino()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        let file = t.0.join("file");
        write(&file, 65536);
        let inode = file.metadata().unwrap().ino();
        assert!(private_file_at(parent, c"file", device, meta.ino()).is_err());
        assert!(private_file_at(parent, c"file", device + 1, inode).is_err());
    }

    #[test]
    fn skips_other_devices_and_rejects_directory_changes() {
        let t = Scratch::new();
        let root = File::open(&t.0).unwrap();
        root.set_modified(std::time::SystemTime::UNIX_EPOCH).unwrap();
        let meta = root.metadata().unwrap();
        let device = meta.dev() as libc::dev_t;
        let fd = root.as_raw_fd();
        let other = classify(fd, c".", device + 1, meta.ino(), libc::DT_DIR).unwrap();
        assert!(matches!(other, Kind::Skip));
        let dir = Directory::open(fd, c".", device, meta.ino()).unwrap();
        write(&t.0.join("new-entry"), 4096);
        assert!(dir.check_unchanged().is_err());
    }

    #[test]
    fn mismatched_or_excess_links_invalidate_the_result() {
        let mut total = Total::default();
        let file = PrivateFile { bytes: 8192, links: 2 };
        total.record(7, file).unwrap();
        assert!(total.record(7, PrivateFile { links: 1, ..file }).is_err());
        assert!(total.record(7, PrivateFile { links: 3, ..file }).is_err());
        assert!(total.record(7, PrivateFile { bytes: 0, ..file }).is_err());
        total.record(7, file).unwrap();
        assert!(total.record(7, file).is_err());
    }
}
