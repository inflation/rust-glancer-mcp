//! Linux experiment. Drain a nonblocking kernel queue directly at each cache hit.
use super::{Inputs, TARGET_DIRS};
use inotify::{Inotify, WatchDescriptor, WatchMask};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, PartialEq)]
enum Interest {
    Content,
    Name,
    DirectoryEntries,
}

pub(super) struct Watch {
    kernel: Inotify,
    armed: std::time::Instant,
    target_dirs: HashSet<WatchDescriptor>,
    // Only these child names can affect the lookup. A nameless event always invalidates.
    children: HashMap<WatchDescriptor, HashSet<OsString>>,
}

impl Watch {
    pub(super) fn new(inputs: &Inputs) -> io::Result<Self> {
        let mut watch = Self {
            kernel: Inotify::init()?,
            armed: std::time::Instant::now(),
            target_dirs: HashSet::new(),
            children: HashMap::new(),
        };
        let mut directories = HashMap::new();
        for (path, _) in &inputs.files {
            watch.cover(path, Interest::Content, &mut directories)?;
        }
        for start in Inputs::manifest_dirs(&inputs.files) {
            for name in ["src/lib.rs", "src/main.rs", "build.rs"] {
                watch.cover(&start.join(name), Interest::Name, &mut directories)?;
            }
            for name in TARGET_DIRS {
                let dir = start.join(name);
                watch.cover(&dir, Interest::DirectoryEntries, &mut directories)?;
                if let Some(id) = directories.get(&dir) {
                    watch.target_dirs.insert(id.clone());
                    for entry in fs::read_dir(&dir)? {
                        let entry = entry?;
                        let kind = entry.file_type()?;
                        if kind.is_symlink() {
                            return Err(io::Error::other(
                                "symlinked target requires snapshot validation",
                            ));
                        }
                        if kind.is_dir() {
                            watch.cover(
                                &entry.path().join("main.rs"),
                                Interest::Name,
                                &mut directories,
                            )?;
                        }
                    }
                }
            }
        }
        Ok(watch)
    }

    fn cover(
        &mut self,
        file: &Path,
        interest: Interest,
        directories: &mut HashMap<PathBuf, WatchDescriptor>,
    ) -> io::Result<()> {
        if !file.is_absolute() {
            return Err(io::Error::other("relative watcher path"));
        }
        // Arm each parent before examining its child. If a component is missing,
        // its creation or replacement will invalidate this entry.
        let mut parent = None;
        let ancestors: Vec<_> = file.ancestors().collect();
        for path in ancestors.into_iter().rev() {
            if let Some(id) = parent {
                self.children.entry(id).or_default().insert(
                    path.file_name()
                        .ok_or_else(|| io::Error::other("unsupported path component"))?
                        .into(),
                );
            }
            if let Some(id) = directories.get(path) {
                parent = Some(id.clone());
                continue;
            }
            let metadata = match fs::symlink_metadata(path) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e),
            };
            let mask = WatchMask::DONT_FOLLOW
                | WatchMask::ATTRIB
                | WatchMask::MOVE_SELF
                | WatchMask::DELETE_SELF;
            if path == file && metadata.is_file() {
                if interest == Interest::Content {
                    // Watch the inode too, including writes through another hard link.
                    self.kernel.watches().add(path, mask | WatchMask::MODIFY)?;
                }
                return Ok(());
            }
            if !metadata.is_dir() || (path == file && interest != Interest::DirectoryEntries) {
                return Err(io::Error::other("unsupported file type for watcher"));
            }
            let id = self.kernel.watches().add(
                path,
                mask | WatchMask::ONLYDIR
                    | WatchMask::CREATE
                    | WatchMask::DELETE
                    | WatchMask::MOVED_FROM
                    | WatchMask::MOVED_TO,
            )?;
            directories.insert(path.into(), id.clone());
            parent = Some(id);
        }
        Ok(())
    }

    pub(super) fn clean(&mut self) -> bool {
        // mmap and remote writes can be invisible to inotify.
        if self.armed.elapsed() >= std::time::Duration::from_secs(30) {
            return false;
        }
        let mut buf = [0; 4096];
        // Bound lock hold time even with an unrelated event storm.
        for _ in 0..8 {
            match self.kernel.read_events(&mut buf) {
                Ok(mut events) => {
                    if events.any(|event| match (event.name, self.children.get(&event.wd)) {
                        (Some(name), Some(children)) => {
                            self.target_dirs.contains(&event.wd) || children.contains(name)
                        }
                        _ => true, // watched inode, invalidated watch, or queue overflow
                    }) {
                        return false;
                    }
                }
                Err(e) => return e.kind() == io::ErrorKind::WouldBlock,
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn immediate_events_and_symlink_fallback() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!("glancer-watch-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let result = (|| {
            let manifest = dir.join("Cargo.toml");
            fs::write(&manifest, "[workspace]")?;
            let hard_link = dir.join("alias");
            fs::hard_link(&manifest, &hard_link)?;
            let inputs = Inputs {
                files: vec![
                    (manifest.clone(), Some(fs::read(&manifest)?)),
                    (dir.join(".cargo/config.toml"), None),
                ],
                targets: Vec::new(),
            };
            let arm = || Watch::new(&inputs);
            let mut watch = arm()?;
            fs::write(dir.join("unrelated"), "")?;
            assert!(watch.clean());
            fs::write(&hard_link, "[workspace]\n")?;
            assert!(!watch.clean());
            let mut watch = arm()?;
            fs::create_dir(dir.join(".cargo"))?;
            fs::write(dir.join(".cargo/config.toml"), "")?;
            assert!(!watch.clean());
            let mut watch = arm()?;
            fs::rename(dir.join(".cargo"), dir.join("moved"))?;
            assert!(!watch.clean());
            symlink(dir.join("moved"), dir.join(".cargo"))?;
            assert!(arm().is_err());
            Ok(())
        })();
        fs::remove_dir_all(&dir)?;
        result
    }

    #[test]
    #[ignore = "run in release mode with GLANCER_BENCH_WORKSPACE set"]
    fn compare_validation_cost() -> io::Result<()> {
        use std::{hint::black_box, time::Instant};
        let root = fs::canonicalize(std::env::var_os("GLANCER_BENCH_WORKSPACE").unwrap())?;
        for start in [root.clone(), root.join("crates/ide")] {
            let inputs = Inputs::capture(&start)?;
            let mut watch = Watch::new(&inputs)?;
            let mut snapshot_ns = Vec::new();
            let mut watch_ns = Vec::new();
            for i in 0..2000 {
                for snapshot in [i % 2 == 0, i % 2 != 0] {
                    let timer = Instant::now();
                    if snapshot {
                        assert!(black_box(Inputs::capture(&start)?) == inputs);
                        snapshot_ns.push(timer.elapsed().as_nanos());
                    } else {
                        assert!(black_box(watch.clean()));
                        watch_ns.push(timer.elapsed().as_nanos());
                    }
                }
            }
            snapshot_ns.sort_unstable();
            watch_ns.sort_unstable();
            println!(
                "{} median lookup validation: snapshot {} ns, watch {} ns",
                start.display(),
                snapshot_ns[1000],
                watch_ns[1000]
            );
        }
        Ok(())
    }
}
