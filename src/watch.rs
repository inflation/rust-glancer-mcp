//! Native filesystem events. Coalesce by path and bound the backlog while a
//! workspace is idle. A lost or ambiguous batch requires rebuilding the watches.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

const MAX_PENDING_PATHS: usize = 4096;

#[derive(Default)]
pub struct Events {
    pub rescan: bool,
    // true for namespace changes (including rename and replacement).
    pub paths: BTreeMap<PathBuf, bool>,
}

impl Events {
    fn record(&mut self, event: notify::Result<Event>) {
        if self.rescan {
            return;
        }
        let Some(event) = event
            .ok()
            .filter(|event| !event.need_rescan() && !event.paths.is_empty())
        else {
            self.require_rescan();
            return;
        };
        use notify::event::{AccessKind, AccessMode, ModifyKind};
        let structural = match event.kind {
            EventKind::Access(AccessKind::Close(AccessMode::Write)) => false,
            EventKind::Access(_) => return,
            EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Metadata(_) | ModifyKind::Any) => {
                false
            }
            _ => true,
        };
        for path in event.paths {
            *self.paths.entry(path).or_default() |= structural;
            if self.paths.len() >= MAX_PENDING_PATHS {
                self.require_rescan();
                return;
            }
        }
    }

    fn require_rescan(&mut self) {
        self.rescan = true;
        self.paths.clear();
    }
}

pub struct NativeWatch {
    backend: RecommendedWatcher,
    pending: Arc<Mutex<Events>>,
    registered: BTreeSet<PathBuf>,
    trees: BTreeSet<PathBuf>,
}

impl NativeWatch {
    pub fn new() -> Result<Self> {
        let pending = Arc::new(Mutex::new(Events::default()));
        let sink = Arc::clone(&pending);
        let backend = notify::recommended_watcher(move |event| sink.lock().unwrap().record(event))
            .context("initialize native filesystem watcher")?;
        Ok(Self {
            backend,
            pending,
            registered: Default::default(),
            trees: Default::default(),
        })
    }

    pub fn arm(&mut self, path: &Path, recursive: bool) -> Result<()> {
        if self.trees.iter().any(|dir| path.starts_with(dir))
            || (!recursive && self.registered.contains(path))
        {
            return Ok(());
        }
        let mode = if recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        self.backend
            .watch(path, mode)
            .with_context(|| format!("watch {}", path.display()))?;
        self.registered.insert(path.into());
        if recursive {
            self.trees.insert(path.into());
        }
        Ok(())
    }

    pub fn take(&self) -> Events {
        std::mem::take(&mut *self.pending.lock().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn native_backend_delivers_creation_and_rename() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("glancer-native-watch-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let run = (|| -> Result<()> {
            let root = dunce::canonicalize(&dir)?;
            let mut watch = NativeWatch::new()?;
            watch.arm(&root, true)?;
            let wait = |path: &Path| -> Result<()> {
                let until = Instant::now() + Duration::from_secs(5);
                loop {
                    let events = watch.take();
                    if events.paths.contains_key(path) {
                        return Ok(());
                    }
                    anyhow::ensure!(
                        Instant::now() < until,
                        "no notification for {}",
                        path.display()
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            let tmp = root.join("editor.tmp");
            let saved = root.join("lib.rs");
            fs::write(&tmp, "fn saved() {}")?;
            wait(&tmp)?;
            fs::rename(tmp, &saved)?;
            wait(&saved)
        })();
        fs::remove_dir_all(dir)?;
        run
    }

    #[test]
    fn lost_events_invalidate_the_batch() {
        let mut events = Events::default();
        events.record(Ok(Event::new(EventKind::Any).add_path("lib.rs".into())));
        events.record(Ok(
            Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan)
        ));
        assert!(events.rescan && events.paths.is_empty());
    }
}
