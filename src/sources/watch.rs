use inotify::{EventMask as E, Inotify, WatchDescriptor, WatchMask as M};
use std::{
    collections::{BTreeSet, HashMap},
    io,
    path::{Path, PathBuf},
};

pub(super) enum Pending {
    Files(BTreeSet<PathBuf>),
    Rescan,
}

pub(super) struct SourceWatch {
    kernel: Inotify,
    by_path: HashMap<PathBuf, WatchDescriptor>,
    dirs: HashMap<WatchDescriptor, PathBuf>,
    files: HashMap<WatchDescriptor, BTreeSet<PathBuf>>,
}

impl SourceWatch {
    pub(super) fn new() -> io::Result<Self> {
        Ok(Self {
            kernel: Inotify::init()?,
            by_path: HashMap::new(),
            dirs: HashMap::new(),
            files: HashMap::new(),
        })
    }

    pub(super) fn arm(&mut self, dir: &Path) -> io::Result<()> {
        let id = self.kernel.watches().add(
            dir,
            M::ONLYDIR
                | M::DONT_FOLLOW
                | M::ATTRIB
                | M::CREATE
                | M::DELETE
                | M::MOVE
                | M::MOVE_SELF
                | M::DELETE_SELF,
        )?;
        if self
            .dirs
            .insert(id, dir.into())
            .is_some_and(|other| other != dir)
        {
            return Err(io::Error::other("aliased watch directory"));
        }
        Ok(())
    }

    pub(super) fn arm_file(&mut self, path: &Path) -> io::Result<()> {
        let id = self.kernel.watches().add(
            path,
            M::DONT_FOLLOW | M::MODIFY | M::ATTRIB | M::MOVE_SELF | M::DELETE_SELF,
        )?;
        if let Some(old) = self.by_path.get(path) {
            // A replaced inode can survive through another hard link.
            return if *old == id {
                Ok(())
            } else {
                Err(io::Error::other("replaced live watch"))
            };
        }
        self.by_path.insert(path.into(), id.clone());
        self.files.entry(id).or_default().insert(path.into());
        Ok(())
    }

    pub(super) fn pending(&mut self) -> Pending {
        let mut paths = BTreeSet::new();
        let mut buffer = [0; 8192];
        for _ in 0..8 {
            let events = match self.kernel.read_events(&mut buffer) {
                Ok(events) => events,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Pending::Files(paths),
                Err(_) => return Pending::Rescan,
            };
            for event in events {
                if let Some(dir) = self.dirs.get(&event.wd) {
                    let Some(name) = event.name else {
                        return Pending::Rescan;
                    };
                    if event.mask.contains(E::ISDIR) {
                        return Pending::Rescan;
                    }
                    paths.insert(dir.join(name));
                } else if let Some(names) = self.files.get(&event.wd) {
                    if event.mask.contains(E::MOVE_SELF) {
                        return Pending::Rescan;
                    }
                    paths.extend(names.iter().cloned());
                    if event.mask.contains(E::IGNORED) {
                        for name in names {
                            self.by_path.remove(name);
                        }
                        self.files.remove(&event.wd);
                    }
                } else {
                    return Pending::Rescan;
                }
            }
        }
        Pending::Rescan
    }
}
