//! Native events invalidate reusable Cargo workspace lookups.
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::{fs, io};

use super::{Inputs, TARGET_DIRS};
use crate::watch::NativeWatch;

#[derive(Clone, Copy, PartialEq)]
enum Interest {
    Content,
    Name,
    DirectoryEntries,
}

pub(super) struct Watch {
    kernel: NativeWatch,
    names: HashSet<PathBuf>,
    content: HashSet<PathBuf>,
    target_dirs: HashSet<PathBuf>,
}
impl Watch {
    pub(super) fn new(inputs: &Inputs) -> io::Result<Self> {
        let mut watch = Self {
            kernel: NativeWatch::new().map_err(io::Error::other)?,
            names: Default::default(),
            content: Default::default(),
            target_dirs: Default::default(),
        };
        for (path, _) in &inputs.files {
            watch.cover(path, Interest::Content)?;
        }
        for start in Inputs::manifest_dirs(&inputs.files) {
            for name in ["src/lib.rs", "src/main.rs", "build.rs"] {
                watch.cover(&start.join(name), Interest::Name)?;
            }
            for name in TARGET_DIRS {
                let dir = start.join(name);
                watch.cover(&dir, Interest::DirectoryEntries)?;
                if dir.is_dir() {
                    for entry in fs::read_dir(dir)? {
                        let entry = entry?;
                        let kind = entry.file_type()?;
                        if kind.is_symlink() {
                            return Err(io::Error::other(
                                "linked target requires Cargo resolution",
                            ));
                        }
                        if kind.is_dir() {
                            watch.cover(&entry.path().join("main.rs"), Interest::Name)?;
                        }
                    }
                }
            }
        }
        Ok(watch)
    }
    fn cover(&mut self, file: &Path, interest: Interest) -> io::Result<()> {
        if interest == Interest::Content {
            self.content.insert(file.into());
        }
        let ancestors: Vec<_> = file.ancestors().collect();
        for path in ancestors.into_iter().rev() {
            if path.parent().is_some() {
                self.names.insert(path.into());
            }
            let meta = match fs::symlink_metadata(path) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) => return Err(e),
            };
            if meta.is_dir() {
                self.kernel.arm(path, false).map_err(io::Error::other)?;
                if path == file && interest == Interest::DirectoryEntries {
                    self.target_dirs.insert(path.into());
                }
            } else if path == file && meta.is_file() {
                if cfg!(target_os = "linux") && interest == Interest::Content {
                    self.kernel.arm(path, false).map_err(io::Error::other)?;
                }
            } else {
                return Err(io::Error::other("unsupported workspace watch path"));
            }
        }
        Ok(())
    }
    pub(super) fn clean(&self) -> bool {
        let events = self.kernel.take();
        !events.rescan
            && !events.paths.iter().any(|(p, structural)| {
                self.content.contains(p)
                    || *structural
                        && (self.names.contains(p)
                            || p.parent().is_some_and(|dir| self.target_dirs.contains(dir)))
            })
    }
}
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    fn wait_until_dirty(watch: &Watch) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while watch.clean() {
            assert!(Instant::now() < deadline, "workspace watch stayed clean");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn native_events_and_symlink_cache_exclusion() -> io::Result<()> {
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
            let watch = arm()?;
            fs::write(dir.join("unrelated"), "")?;
            assert!(watch.clean());
            fs::write(&hard_link, "[workspace]\n")?;
            wait_until_dirty(&watch);
            let watch = arm()?;
            fs::create_dir(dir.join(".cargo"))?;
            fs::write(dir.join(".cargo/config.toml"), "")?;
            wait_until_dirty(&watch);
            let watch = arm()?;
            fs::rename(dir.join(".cargo"), dir.join("moved"))?;
            wait_until_dirty(&watch);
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
        use std::hint::black_box;
        let root = fs::canonicalize(std::env::var_os("GLANCER_BENCH_WORKSPACE").unwrap())?;
        for start in [root.clone(), root.join("crates/ide")] {
            let inputs = Inputs::capture(&start)?;
            let watch = Watch::new(&inputs)?;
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
