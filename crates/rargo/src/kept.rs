//! A test's write to the worktree never silently replaces a local file that changed while the command ran.

use crate::place::within;
use crate::scan::{Index, hash_file};
use rargo_proto::Write;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// The name a test's version of `path` gets when the local file is kept.
pub fn aside(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".rargo-test");
    path.with_file_name(name)
}

fn path_of(w: &mut Write) -> &mut String {
    match w {
        Write::Dir { path } | Write::Remove { path } | Write::Symlink { path, .. } | Write::File { path, .. } | Write::Text { path, .. } => path,
    }
}

// ctime changes on rename. Compare the inode, mode, modification time and contents
// of the entry actually displaced by the commit.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Version {
    Missing,
    Present { dev: u64, ino: u64, mode: u32, mtime: i64, hash: Option<[u8; 32]> },
}

impl Version {
    fn observe(path: &Path) -> std::io::Result<(Self, i64)> {
        use rargo_net::io::file;
        let md = match file::symlink_metadata(path) {
            Ok(md) => md,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Self::Missing, 0)),
            Err(e) => return Err(e),
        };
        let hash = if md.is_file() {
            Some(hash_file(path, md.len())?)
        } else if md.is_symlink() {
            Some(*blake3::hash(file::read_link(path)?.as_os_str().as_bytes()).as_bytes())
        } else {
            None
        };
        Ok((
            Self::Present { dev: md.dev(), ino: md.ino(), mode: md.mode(), mtime: md.mtime_ns(), hash },
            md.mtime_ns().max(md.ctime() * 1_000_000_000 + md.ctime_nsec()),
        ))
    }

    fn read(path: &Path) -> std::io::Result<Self> {
        Self::observe(path).map(|(version, _)| version)
    }

    fn matches(&self, kind: u32, expected: &[u8; 32]) -> bool {
        matches!(self, Self::Present { mode, hash: Some(hash), .. } if mode & libc::S_IFMT == kind && hash == expected)
    }

    fn matches_write(&self, write: &Write) -> bool {
        match write {
            Write::File { hash, .. } => self.matches(libc::S_IFREG, hash),
            Write::Text { text: Some(text), .. } => self.matches(libc::S_IFREG, blake3::hash(text.as_bytes()).as_bytes()),
            Write::Symlink { target, .. } => self.matches(libc::S_IFLNK, blake3::hash(target).as_bytes()),
            Write::Dir { .. } => matches!(self, Self::Present { mode, .. } if mode & libc::S_IFMT == libc::S_IFDIR),
            _ => *self == Self::Missing,
        }
    }
}

pub(crate) struct Guard {
    pub version: Version,
    pub whole_file: bool,
    pub sidecar: bool,
}

/// Holds back the writes into the worktree `root` (outside `targets`) whose local file changed since the
/// snapshot was taken: the local file stays, and a test's new content goes beside it, at `aside`. `written`
/// is every path this command has written so far, which a later write may replace. Returns the writes to
/// place and one warning per file kept.
pub fn keep_edits(
    root: &Path,
    targets: &[String],
    sent: &Index,
    since_ns: i64,
    written: &mut BTreeMap<PathBuf, Write>,
    writes: Vec<Write>,
) -> (Vec<Write>, Vec<String>, BTreeMap<PathBuf, Guard>) {
    let mut guards = BTreeMap::new();
    let mut out = Vec::with_capacity(writes.len());
    let mut notes = Vec::new();
    let mut writes = writes;
    let reserved: BTreeSet<_> = writes.iter_mut().map(|w| PathBuf::from(path_of(w).as_str())).collect();
    for mut w in writes {
        let abs = PathBuf::from(path_of(&mut w).as_str());
        let ours = !within(root, &abs)
            || matches!(w, Write::Dir { .. })
            || within(&root.join("target"), &abs)
            || within(&root.join(".git"), &abs)
            || targets.iter().any(|t| Path::new(t) == abs || within(Path::new(t), &abs));
        let rel = abs.strip_prefix(root).map(|r| r.as_os_str().as_bytes().to_vec()).unwrap_or_default();
        if ours {
            out.push(w);
            continue;
        }
        let Ok((version, changed_at)) = Version::observe(&abs) else {
            notes.push(format!("warning: skipped test write to `{}`: could not verify the local file\n", abs.display()));
            continue;
        };
        let unchanged = match (written.get(&abs), sent.files.get(&rel)) {
            (Some(previous), _) => version.matches_write(previous),
            (_, Some(entry)) => version.matches(libc::S_IFREG, &entry.hash),
            _ => {
                version == Version::Missing || changed_at < since_ns || matches!(version, Version::Present { mode, .. } if mode & libc::S_IFMT == libc::S_IFDIR)
            }
        };
        if unchanged {
            guards.insert(abs.clone(), Guard { version, whole_file: matches!(w, Write::File { .. }), sidecar: false });
            written.insert(abs, w.clone());
            out.push(w);
            continue;
        }
        let shown = abs.strip_prefix(root).unwrap_or(&abs).display().to_string();
        if let Write::File { hash, .. } = &w
            && sent.files.get(rel.as_slice()).is_some_and(|e| e.hash == *hash)
        {
            continue;
        }
        match w {
            Write::Remove { .. } | Write::Text { text: None, .. } => {
                notes.push(format!("warning: `{shown}` changed while rargo ran, so rargo kept it, though a test removed it\n"));
            }
            mut w => {
                let to = aside(&abs);
                if reserved.contains(&to)
                    || written.contains_key(&to)
                    || !rargo_net::io::file::symlink_metadata(&to).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    notes.push(format!("warning: kept `{shown}`; skipped the test write because `{}` is unavailable\n", to.display()));
                    continue;
                }
                notes.push(format!(
                    "warning: `{shown}` changed while rargo ran, so rargo kept it; what a test wrote there is in `{}`\n",
                    to.strip_prefix(root).unwrap_or(&to).display()
                ));
                *path_of(&mut w) = to.to_string_lossy().into_owned();
                guards.insert(to.clone(), Guard { version: Version::Missing, whole_file: matches!(w, Write::File { .. }), sidecar: true });
                written.insert(to, w.clone());
                out.push(w);
            }
        }
    }
    (out, notes, guards)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::Entry;

    fn entry(bytes: &[u8]) -> Entry {
        Entry { size: bytes.len() as u64, mtime_ns: 0, ctime_ns: 0, ino: 0, hash: *blake3::hash(bytes).as_bytes(), hashed_at_ns: 0 }
    }

    fn file(path: &Path, bytes: &[u8]) -> Write {
        Write::File { path: path.to_string_lossy().into_owned(), hash: *blake3::hash(bytes).as_bytes(), size: bytes.len() as u64, exec: false }
    }

    fn paths(writes: &[Write]) -> Vec<String> {
        writes
            .iter()
            .map(|w| {
                let mut w = w.clone();
                path_of(&mut w).clone()
            })
            .collect()
    }

    #[test]
    fn a_save_while_a_blob_is_in_flight_keeps_the_local_file() {
        use crate::place::{Placed, Placer};
        use rargo_net::io::file;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("golden.txt");
        file::write(&path, b"original").unwrap();
        let returned = b"remote result";
        let mut sent = Index::default();
        sent.files.insert(b"golden.txt".to_vec(), entry(b"original"));
        let (writes, notes, guards) = keep_edits(dir.path(), &[], &sent, 0, &mut BTreeMap::new(), vec![self::file(&path, returned)]);
        assert!(notes.is_empty());
        let mut placer = Placer::new(&dir.path().join("cache"), Placed::default(), crate::tmp::Names::all());
        placer.guards = guards;
        let hash = *blake3::hash(returned).as_bytes();
        assert_eq!(placer.deliver(dir.path(), &[], vec![], writes).unwrap(), vec![hash]);
        placer.part(hash, &returned[..3], false).unwrap();
        file::write(&path, b"editor save").unwrap();
        placer.part(hash, &returned[3..], true).unwrap();
        assert_eq!(file::read(&path).unwrap(), b"editor save");
        assert_eq!(file::read(aside(&path)).unwrap(), returned);
        assert!(placer.warnings[0].contains("golden.txt.rargo-test"));
    }

    #[test]
    fn an_edit_after_the_last_comparison_survives_the_atomic_commit() {
        use rargo_net::io::file;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("notes");
        file::write(&path, b"initial").unwrap();
        let guard = Guard { version: Version::read(&path).unwrap(), whole_file: true, sidecar: false };
        let dir = tempfile::tempdir_in(root.path()).unwrap();
        let displaced = dir.path().join("entry");
        file::write(&displaced, b"test output").unwrap();
        // Force the save specifically between the last successful comparison and renameat2.
        file::write(&path, b"late save").unwrap();
        let warning = guard.commit(&path, dir, false, true).unwrap().unwrap();
        assert_eq!(file::read(aside(&path)).unwrap(), b"test output");
        assert!(warning.contains(aside(&path).to_str().unwrap()));
        assert_eq!(file::read(&path).unwrap(), b"late save");

        let dir = tempfile::tempdir_in(root.path()).unwrap();
        assert!(guard.commit(&path, dir, true, true).unwrap().is_some());
        assert_eq!(file::read(&path).unwrap(), b"late save");

        let missing = Guard { version: Version::Missing, whole_file: true, sidecar: true };
        let dir = tempfile::tempdir_in(root.path()).unwrap();
        file::write(dir.path().join("entry"), b"another test").unwrap();
        assert!(missing.commit(&path, dir, false, true).unwrap().is_some());
        assert_eq!(file::read(&path).unwrap(), b"late save");
    }

    #[test]
    fn a_file_edited_while_the_test_ran_is_kept_and_the_tests_version_goes_beside_it() {
        rargo_net::io::sim::test(|| {
            let root = rargo_net::io::sim::tempdir();
            let s = |n: &str| root.join(n).to_string_lossy().into_owned();
            let w = |n: &str| rargo_net::io::file::write(root.join(n), n.as_bytes()).unwrap();
            for n in ["notes.txt", "golden.txt", "same.txt", "ignored.log"] {
                rargo_net::io::file::write(root.join(n), b"original\n").unwrap();
            }
            let mut sent = Index::default();
            for n in ["notes.txt", "golden.txt", "same.txt", "gone.txt"] {
                sent.files.insert(n.as_bytes().to_vec(), entry(b"original\n"));
            }
            rargo_net::io::sleep(std::time::Duration::from_millis(10));
            let since = rargo_net::io::system_now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as i64;
            rargo_net::io::sleep(std::time::Duration::from_millis(10));
            w("notes.txt");
            w("same.txt");
            w("new.txt");
            let mut written = BTreeMap::new();
            let writes = vec![
                file(&root.join("notes.txt"), b"original\nappended by test\n"),
                file(&root.join("golden.txt"), b"regenerated\n"),
                file(&root.join("same.txt"), b"original\n"),
                file(&root.join("ignored.log"), b"log\n"),
                file(&root.join("new.txt"), b"made by test\n"),
                file(&root.join("gone.txt"), b"made by test\n"),
                Write::Remove { path: s("notes.txt") },
                Write::Dir { path: s("gen") },
                file(&root.join("target/debug/out"), b"x"),
            ];
            let (kept, notes, _) = keep_edits(&root, &[], &sent, since, &mut written, writes);
            assert_eq!(
                paths(&kept),
                [
                    s("notes.txt.rargo-test"),
                    s("golden.txt"),
                    s("ignored.log"),
                    s("new.txt.rargo-test"),
                    s("gone.txt.rargo-test"),
                    s("gen"),
                    s("target/debug/out"),
                ],
                "an unchanged file and one the snapshot did not hold that predates the run are written in place; a test that \
                 rewrote what it was sent writes nothing"
            );
            expect_test::expect![[r#"
                warning: `notes.txt` changed while rargo ran, so rargo kept it; what a test wrote there is in `notes.txt.rargo-test`
                warning: `new.txt` changed while rargo ran, so rargo kept it; what a test wrote there is in `new.txt.rargo-test`
                warning: `gone.txt` changed while rargo ran, so rargo kept it; what a test wrote there is in `gone.txt.rargo-test`
                warning: `notes.txt` changed while rargo ran, so rargo kept it, though a test removed it
            "#]]
            .assert_eq(&notes.concat());
            rargo_net::io::file::write(root.join("golden.txt"), b"regenerated\n").unwrap();
            let (again, notes, _) = keep_edits(&root, &[], &sent, since, &mut written, vec![file(&root.join("golden.txt"), b"twice\n")]);
            assert_eq!((paths(&again), notes.len()), (vec![s("golden.txt")], 0), "a file this command wrote may be written again");
            w("golden.txt");
            w("golden.txt.rargo-test");
            let (later, warnings, _) = keep_edits(&root, &[], &sent, since, &mut written, vec![file(&root.join("golden.txt"), b"third")]);
            assert!(later.is_empty());
            assert!(warnings[0].contains("skipped the test write"));
        });
    }
}

impl Guard {
    /// Materialize the incoming entry beside the destination, then publish it. An exchange
    /// leaves the exact displaced inode in our private directory, even if an editor saved
    /// between the last check and the syscall.
    pub(crate) fn place(&self, path: &Path, remove: bool, prepare: impl FnOnce(&Path) -> std::io::Result<()>) -> std::io::Result<Option<String>> {
        use rargo_net::io::file;
        let parent = path.parent().ok_or_else(|| std::io::Error::other("worktree write has no parent"))?;
        if remove && self.version == Version::Missing {
            return Ok((Version::read(path)? != Version::Missing).then(|| format!("warning: kept newly created `{}` despite test removal\n", path.display())));
        }
        file::create_dir_all(parent)?;
        let dir = tempfile::Builder::new().prefix(".rargo-placement-").tempdir_in(parent)?;
        let staged = dir.path().join("entry");
        if !remove {
            prepare(&staged)?;
        }
        let matched = Version::read(path)? == self.version;
        self.commit(path, dir, remove, matched)
    }

    // The directory entry may change even after the final comparison.
    fn commit(&self, path: &Path, dir: tempfile::TempDir, remove: bool, matched: bool) -> std::io::Result<Option<String>> {
        use rargo_net::io::file;
        use std::io::ErrorKind;
        let staged = dir.path().join("entry");
        let conflict = || -> std::io::Result<Option<String>> {
            if !remove && !self.sidecar {
                let other = aside(path);
                match crate::kernel::publish(&staged, &other, false) {
                    Ok(()) => return Ok(Some(format!("warning: kept `{}`; test output is in `{}`\n", path.display(), other.display()))),
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(Some(format!("warning: kept `{}`; skipped conflicting test write\n", path.display())))
        };
        if !matched {
            return conflict();
        }
        if self.version == Version::Missing {
            return match crate::kernel::publish(&staged, path, false) {
                Ok(()) => Ok(None),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => conflict(),
                Err(e) => Err(e),
            };
        }
        let incoming = if remove { Version::Missing } else { Version::read(&staged)? };
        let result = if remove { crate::kernel::publish(path, &staged, false) } else { crate::kernel::publish(&staged, path, true) };
        match result {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => return conflict(),
            Err(e) => return Err(e),
        }
        // From here on the directory contains user data. Disarm recursive cleanup before
        // any fallible operation. In particular, never recursively discard a displaced directory.
        let recovery = dir.keep();
        if Version::read(&staged).is_ok_and(|actual| actual == self.version) {
            let removed = match file::symlink_metadata(&staged) {
                Ok(md) if md.is_dir() => file::remove_dir(&staged),
                Ok(_) => file::remove_file(&staged),
                Err(e) => Err(e),
            };
            if removed.is_ok() {
                file::remove_dir(recovery)?;
                return Ok(None);
            }
        }
        // Restore a removed file only if another writer hasn't already recreated it.
        if remove && crate::kernel::publish(&staged, path, false).is_ok() {
            file::remove_dir(recovery)?;
            return Ok(Some(format!("warning: kept `{}`; skipped conflicting test removal\n", path.display())));
        }
        // If our output still occupies the name, exchange the local edit back into place.
        // Preserve whatever this second exchange displaced, including a second editor save.
        if !remove && Version::read(path).is_ok_and(|v| v == incoming) && crate::kernel::publish(&staged, path, true).is_ok() {
            let other = aside(path);
            if !self.sidecar && crate::kernel::publish(&staged, &other, false).is_ok() {
                file::remove_dir(recovery)?;
                return Ok(Some(format!("warning: restored concurrent edit to `{}`; the other version is in `{}`\n", path.display(), other.display())));
            }
            return Ok(Some(format!("warning: restored concurrent edit to `{}`; the other version is in `{}`\n", path.display(), staged.display())));
        }
        Ok(Some(format!("warning: concurrent change to `{}`; the displaced local version is preserved at `{}`\n", path.display(), staged.display())))
    }
}
