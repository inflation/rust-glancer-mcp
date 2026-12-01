//! Reuse Cargo's answer within a long-lived client. A short-lived query client
//! resolves once; it neither writes a cache file nor changes the host protocol.
use crate::cargo_project::cargo;
#[cfg(all(target_os = "linux", feature = "workspace-watch"))]
mod watch;
use anyhow::{Context, Result};
use std::{
    collections::VecDeque,
    env, fs, io,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

#[derive(PartialEq)]
struct Inputs {
    files: Vec<(PathBuf, Option<Vec<u8>>)>,
    // Removing the only inferred target can make a previously valid member invalid.
    targets: Vec<PathBuf>,
}

const TARGET_DIRS: [&str; 4] = ["src/bin", "examples", "benches", "tests"];

// Cargo infers single-file targets and directory targets with a main.rs.
pub(crate) fn inferred_targets(
    start: &Path,
    detect_links: bool,
) -> io::Result<(Vec<PathBuf>, bool)> {
    let mut paths = Vec::new();
    let mut linked = detect_links && start.join("src").is_symlink();
    for name in ["src/lib.rs", "src/main.rs", "build.rs"] {
        let path = start.join(name);
        linked = linked || (detect_links && path.is_symlink());
        if path.is_file() {
            paths.push(path);
        }
    }
    for dir in TARGET_DIRS {
        let dir = start.join(dir);
        linked = linked || (detect_links && dir.is_symlink());
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            if entry.file_name().as_encoded_bytes().starts_with(b".") {
                continue;
            }
            let path = entry.path();
            let kind = entry.file_type()?;
            // Cargo classifies the directory entry itself. A link named
            // foo.rs is a candidate even before its destination exists.
            if kind.is_dir() {
                let main = path.join("main.rs");
                linked = linked || (detect_links && main.is_symlink());
                if main.is_file() {
                    paths.push(main);
                }
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                linked |= detect_links && kind.is_symlink();
                paths.push(path);
            }
        }
    }
    paths.sort_unstable();
    Ok((paths, linked))
}

impl Inputs {
    // Cargo also parses potential workspace manifests above the caller.
    fn manifest_dirs(files: &[(PathBuf, Option<Vec<u8>>)]) -> impl Iterator<Item = &Path> {
        files
            .iter()
            .filter(|(p, bytes)| p.ends_with("Cargo.toml") && bytes.is_some())
            .filter_map(|(p, _)| p.parent())
    }

    fn capture(start: &Path) -> io::Result<Self> {
        let mut files = Vec::new();
        let mut add = |path: PathBuf| -> io::Result<()> {
            let bytes = match crate::files::read_bytes(&path) {
                Ok(bytes) => Some(bytes),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };
            if bytes.is_some() && path.ends_with("Cargo.toml") && path.is_symlink() {
                return Err(io::Error::other(
                    "symlinked manifest requires Cargo resolution",
                ));
            }
            files.push((path, bytes));
            Ok(())
        };
        for dir in start.ancestors() {
            for name in [
                "Cargo.toml",
                ".cargo/config.toml",
                ".cargo/config",
                "rust-toolchain.toml",
                "rust-toolchain",
            ] {
                add(dir.join(name))?;
            }
        }
        if let Some(home) = env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .or_else(|| env::home_dir().map(|h| h.join(".cargo")))
        {
            let home = start.join(home);
            add(home.join("config.toml"))?;
            add(home.join("config"))?;
        }
        let mut targets = Vec::new();
        for dir in Self::manifest_dirs(&files) {
            targets.extend(inferred_targets(dir, false)?.0);
        }
        targets.sort_unstable();
        Ok(Self { targets, files })
    }

    fn manifest(&self, dir: &Path) -> Option<toml::Table> {
        let manifest = dir.join("Cargo.toml");
        let bytes = self
            .files
            .iter()
            .find(|(p, _)| p == &manifest)?
            .1
            .as_ref()?;
        std::str::from_utf8(bytes).ok()?.parse().ok()
    }

    // Implicit path-dependency membership can change when a third crate edits
    // its dependencies. Only reuse a result explained by an explicit workspace.
    fn explicit(&self, start: &Path, root: &Path) -> Option<bool> {
        for (path, bytes) in &self.files {
            if (path.ends_with("config.toml") || path.ends_with("config"))
                && let Some(bytes) = bytes
            {
                let config: toml::Table = std::str::from_utf8(bytes).ok()?.parse().ok()?;
                if config.contains_key("include") {
                    return None;
                }
            }
        }
        let doc = self.manifest(root)?;
        let workspace = doc.get("workspace")?.as_table()?;
        if workspace.contains_key("default-members") {
            return None;
        }
        let current = self.manifest(start)?;
        if let Some(package) = current.get("package").or_else(|| current.get("project")) {
            let auto = |key: &str| package.get(key).and_then(|v| v.as_bool()) != Some(false);
            let inferred =
                |name, key| auto(key) && self.targets.binary_search(&start.join(name)).is_ok();
            if !(inferred("src/lib.rs", "autolib") || inferred("src/main.rs", "autobins")) {
                return None;
            }
        }
        if root == start {
            return Some(true);
        }
        let relative = start.strip_prefix(root).ok()?;
        // An explicit redirect can traverse a symlink outside the ancestry we watch.
        if current
            .get("package")
            .or_else(|| current.get("project"))?
            .get("workspace")
            .is_some()
        {
            return None;
        }
        let options = glob::MatchOptions {
            require_literal_separator: true,
            ..Default::default()
        };
        Some(
            workspace
                .get("members")?
                .as_array()?
                .iter()
                .filter_map(|v| glob::Pattern::new(v.as_str()?.trim_end_matches('/')).ok())
                .any(|p| p.matches_path_with(relative, options)),
        )
    }
}

struct Entry {
    start: PathBuf,
    root: PathBuf,
    inputs: Inputs,
    #[cfg(all(target_os = "linux", feature = "workspace-watch"))]
    watch: Option<watch::Watch>,
}

#[derive(Default)]
struct Resolver(Mutex<VecDeque<Entry>>);

impl Resolver {
    fn resolve(&self, start: &Path, locate: impl FnOnce() -> Result<PathBuf>) -> Result<PathBuf> {
        #[cfg(all(target_os = "linux", feature = "workspace-watch"))]
        {
            let mut entries = self.0.lock().unwrap();
            if let Some(index) = entries.iter().position(|e| e.start == start)
                && let Some(watch) = &mut entries[index].watch
            {
                if watch.clean() {
                    return Ok(entries[index].root.clone());
                }
                entries.remove(index);
            }
        }
        let inputs = Inputs::capture(start).ok();
        if let Some(inputs) = &inputs {
            let entries = self.0.lock().unwrap();
            if let Some(hit) = entries
                .iter()
                .find(|entry| entry.start == start && entry.inputs == *inputs)
            {
                return Ok(hit.root.clone());
            }
        }
        // Cargo runs without a shared lock, so independent clients can resolve concurrently.
        let root = locate()?;
        if let Some(inputs) = inputs
            && inputs.explicit(start, &root) == Some(true)
        {
            // Arm before the final snapshot so edits during registration cannot be lost.
            #[cfg(all(target_os = "linux", feature = "workspace-watch"))]
            let watch = watch::Watch::new(&inputs).ok();
            if Inputs::capture(start).ok().as_ref() != Some(&inputs) {
                return Ok(root);
            }
            let mut entries = self.0.lock().unwrap();
            entries.retain(|entry| entry.start != start);
            entries.push_front(Entry {
                start: start.into(),
                root: root.clone(),
                inputs,
                #[cfg(all(target_os = "linux", feature = "workspace-watch"))]
                watch,
            });
            entries.truncate(32);
        }
        Ok(root)
    }
}

static CACHE: OnceLock<Resolver> = OnceLock::new();

pub fn enable_client_cache() {
    CACHE.get_or_init(Resolver::default);
}

pub fn locate(start: &Path, ctx: &crate::request::Request<'_>) -> Result<PathBuf> {
    let locate = || {
        let manifest = cargo(
            ctx,
            start,
            &["locate-project", "--workspace", "--message-format", "plain"],
        )?;
        Ok(dunce::canonicalize(manifest.trim())?
            .parent()
            .context("invalid workspace manifest")?
            .into())
    };
    match CACHE.get() {
        Some(cache) => cache.resolve(start, locate),
        None => locate(),
    }
}
