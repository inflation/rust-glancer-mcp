//! Inputs for a live language-server generation. Cargo describes local package
//! roots; a snapshot taken before launch distinguishes its graph from later saves.
use crate::watch::NativeWatch;

mod module_graph;
mod project;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::{fs, io};

use anyhow::{Context, Result};
use module_graph::Configuration;

use crate::files::{Stamp, read_bytes};
use crate::request::Request;

#[derive(Clone, Ord, PartialOrd, Eq, PartialEq)]
struct ModuleContext {
    host: bool,
    file: PathBuf,
    base: PathBuf,
    features: BTreeSet<String>,
}
type Children = Vec<(PathBuf, PathBuf)>;

#[derive(Default)]
struct Snapshot {
    dirs: BTreeSet<PathBuf>,
    graph: BTreeMap<PathBuf, Option<Vec<u8>>>,
    cache_tags: BTreeMap<PathBuf, bool>,
    watch: Option<NativeWatch>,
    // Lexical and resolved names whose creation or replacement changes the inventory.
    interests: BTreeSet<PathBuf>,
    rust: BTreeMap<PathBuf, Stamp>,
    layout_dirs: BTreeSet<PathBuf>,
    foreign: BTreeSet<PathBuf>,
    edges: BTreeMap<PathBuf, BTreeMap<ModuleContext, Children>>,
    target_layouts: BTreeMap<PathBuf, Vec<PathBuf>>,
    linked_layouts: BTreeMap<PathBuf, Vec<PathBuf>>,
    module_links: BTreeMap<PathBuf, Option<PathBuf>>,
}

#[derive(Default)]
pub struct Sources {
    roots: BTreeSet<PathBuf>,
    aliases: BTreeMap<PathBuf, PathBuf>,
    graph_files: BTreeSet<PathBuf>,
    member_patterns: Vec<glob::Pattern>,
    excluded_patterns: Vec<glob::Pattern>,
    workspace: PathBuf,
    extra_sources: BTreeSet<PathBuf>,
    host_targets: BTreeSet<PathBuf>,
    target_targets: BTreeSet<PathBuf>,
    configuration: Configuration,
    features: BTreeMap<PathBuf, BTreeSet<String>>,
    cached_targets: BTreeSet<PathBuf>,
    cached_packages: BTreeSet<PathBuf>,
    local_packages: BTreeSet<PathBuf>,
    incomplete: bool,
    retry_locked: Option<std::time::Instant>,
    pub workspace_target: Option<PathBuf>,
    target_dir: PathBuf,
    snapshot: Snapshot,
}

impl Snapshot {
    // Arm before sampling. For a missing input, track its first missing component
    // so arrival of a parent directory causes discovery to extend the watch.
    fn cover(&mut self, path: &Path) -> Result<()> {
        // A symlink in an intermediate directory can move even if the file
        // at its old destination still exists.
        let mut path = path.to_owned();
        for _ in 0..64 {
            if let Some(link) = path.ancestors().filter(|p| p.is_symlink()).last() {
                let parent = link.parent().context("symlink parent")?;
                let dir = dunce::canonicalize(parent)?;
                self.watch.as_mut().unwrap().arm(&dir, false)?;
                self.interests
                    .insert(dir.join(link.file_name().context("symlink name")?));
                let mut target = dir.join(fs::read_link(link)?);
                let suffix = path.strip_prefix(link)?;
                if !suffix.as_os_str().is_empty() {
                    target.push(suffix);
                }
                path = target;
                continue;
            }
            let Some(parent) = path.ancestors().skip(1).find(|dir| dir.is_dir()) else {
                return Ok(());
            };
            let dir = dunce::canonicalize(parent)?;
            self.watch.as_mut().unwrap().arm(&dir, false)?;
            let first = path
                .strip_prefix(parent)?
                .components()
                .next()
                .context("empty watch path")?;
            self.interests.insert(dir.join(first));
            #[cfg(target_os = "linux")]
            if path.is_file() {
                self.watch
                    .as_mut()
                    .unwrap()
                    .arm(&dunce::canonicalize(&path)?, false)?;
            }
            return Ok(());
        }
        anyhow::bail!("too many symlinks watching {}", path.display())
    }
}

pub enum Changes {
    Reload,
    Files {
        changed: Vec<PathBuf>,
        removed: Vec<PathBuf>,
    },
}

impl Sources {
    pub fn new(root: &Path, ctx: &Request<'_>) -> Result<Self> {
        loop {
            ctx.check()?;
            let project = Self::project(root, ctx);
            let sources = Self::capture(root, ctx, project.as_ref())?;
            // Discovery tells us which inputs to watch. Confirm Cargo's answer
            // between the initialized snapshot and a second check of those inputs.
            if Self::project(root, ctx) == project
                && !sources.graph_changed(ctx)?
                && sources
                    .aliases
                    .iter()
                    .all(|(p, target)| dunce::canonicalize(p).ok().as_ref() == Some(target))
            {
                ctx.check()?;
                return Ok(sources);
            }
        }
    }

    pub fn tracks(&self, path: &Path) -> bool {
        self.snapshot.rust.contains_key(path)
    }

    fn graph_changed(&self, ctx: &Request<'_>) -> Result<bool> {
        for (path, previous) in &self.snapshot.graph {
            ctx.check()?;
            if read_bytes(path).ok() != *previous {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn is_target(&self, path: &Path) -> bool {
        self.extra_sources.contains(path)
    }

    pub fn is_rust_source(&self, path: &Path) -> bool {
        self.is_target(path)
            || self.cached_targets.contains(path)
            || self.snapshot.edges.contains_key(path)
            || self.snapshot.module_links.iter().any(|(link, target)| {
                link.extension().is_some_and(|e| e == "rs") && target.as_deref() == Some(path)
            })
    }

    pub fn owns_local_source(&self, path: &Path) -> bool {
        self.external_source(path)
            || (self.tracks(path)
                && path
                    .ancestors()
                    .any(|dir| self.local_packages.contains(dir)))
    }

    pub fn owns_cached(&self, file: &Path, cache: &Path) -> bool {
        self.cached_targets.contains(file)
            || file
                .ancestors()
                .skip(1)
                .take_while(|dir| dir.starts_with(cache))
                .find(|dir| dir.join("Cargo.toml").is_file())
                .is_some_and(|dir| self.cached_packages.contains(dir))
    }

    pub fn foreign_package(&self, path: &Path) -> bool {
        path.ancestors()
            .find(|p| self.roots.contains(*p) || self.snapshot.foreign.contains(*p))
            .is_some_and(|p| self.snapshot.foreign.contains(p))
    }
    pub fn external_source(&self, path: &Path) -> bool {
        self.is_rust_source(path)
    }

    fn module_target(link: &Path) -> Option<PathBuf> {
        dunce::canonicalize(link).ok().filter(|target| {
            target.is_dir() || (link.extension().is_some_and(|ext| ext == "rs") && target.is_file())
        })
    }

    fn scan_files(&self, ctx: &Request<'_>) -> Result<Snapshot> {
        let mut watch = NativeWatch::new()?;
        // These backends watch subtrees natively. Linux registers individual directories
        // and file inodes to also receive writes through external hard links.
        if cfg!(any(windows, target_os = "macos")) {
            for root in &self.roots {
                watch.arm(root, true)?;
            }
        }
        let mut next = Snapshot {
            watch: Some(watch),
            ..Snapshot::default()
        };
        let caches = crate::cargo_project::cache_roots(&self.workspace, ctx)?;
        let mut dirs: Vec<_> = self.roots.iter().cloned().collect();
        let mut seen = BTreeSet::new();
        let source_dirs: BTreeSet<PathBuf> = self
            .extra_sources
            .iter()
            .filter_map(|p| dunce::canonicalize(p.parent()?).ok())
            .collect();
        dirs.extend(
            source_dirs
                .iter()
                .filter(|p| self.roots.iter().any(|r| p.starts_with(r)))
                .cloned(),
        );
        while let Some(dir) = dirs.pop() {
            ctx.check()?;
            if caches.contains(&dir) || !seen.insert(dir.clone()) {
                continue;
            }
            // Cargo allows target-dir to coincide with the package or its src/
            // directory. In that layout this subtree also contains real modules.
            let build_cache = (dir == self.target_dir || dir.ends_with("target"))
                && !self.roots.contains(&dir)
                && !self.extra_sources.iter().any(|p| p.starts_with(&dir));
            if build_cache && dir == self.target_dir {
                continue;
            }
            let Ok(m) = fs::symlink_metadata(&dir) else {
                continue;
            };
            if !m.is_dir() {
                continue;
            }
            next.watch.as_mut().unwrap().arm(&dir, false)?;
            // Cargo may list a member below an independent fixture. Known package
            // roots are also scheduled separately, so skipping this subtree is safe.
            if !self.roots.contains(&dir) && dir.join("Cargo.toml").is_file() {
                next.cover(&dir.join("Cargo.toml"))?;
                if let Ok(relative) = dir.strip_prefix(&self.workspace) {
                    let opts = glob::MatchOptions {
                        require_literal_separator: true,
                        ..Default::default()
                    };
                    if self
                        .member_patterns
                        .iter()
                        .any(|p| p.matches_path_with(relative, opts))
                        && !self
                            .excluded_patterns
                            .iter()
                            .any(|p| p.matches_path_with(relative, opts))
                    {
                        Self::record_graph(&mut next, &dir.join("Cargo.toml"))?;
                    }
                }
                next.foreign.insert(dir);
                continue;
            }
            // Cargo may use a custom target directory while old build outputs
            // remain in target/. A Cargo cache tag distinguishes those from source.
            if build_cache {
                let tag = dir.join("CACHEDIR.TAG");
                next.cover(&tag)?;
                let cache = Self::cache_tag(&tag);
                next.cache_tags.insert(tag, cache);
                if cache {
                    continue;
                }
            }
            next.dirs.insert(dir.clone());
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    continue;
                }
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("list source directory {}", dir.display()));
                }
            };
            for (index, entry) in entries.enumerate() {
                if index % 128 == 0 {
                    ctx.check()?;
                }
                let entry = entry?;
                let path = entry.path();
                let kind = match entry.file_type() {
                    Ok(k) => k,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e.into()),
                };
                if matches!(
                    entry.file_name().to_str(),
                    Some(".git" | ".jj" | ".hg" | ".svn")
                ) {
                    continue;
                }
                if kind.is_symlink() && source_dirs.iter().any(|p| dir.starts_with(p)) {
                    // Keep unresolved links too: a target can appear outside the
                    // watched tree without any event on the link's own parent.
                    let target = Self::module_target(&path);
                    next.module_links.insert(path.clone(), target.clone());
                }
                if kind.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|s| s == "rs") {
                    Self::record_source(&mut next, &path)?;
                }
            }
        }
        // An empty linked examples/ directory has no targets in Cargo
        // metadata yet. Its first target can appear
        // outside every watched source directory without a local event.
        for alias in self.aliases.keys() {
            next.cover(alias)?;
        }
        for root in &self.roots {
            if let Ok((targets, linked)) = crate::workspace::inferred_targets(root, true) {
                if linked {
                    next.linked_layouts.insert(root.clone(), targets.clone());
                    for name in ["src", "src/bin", "examples", "benches", "tests"] {
                        let dir = root.join(name);
                        next.cover(&dir)?;
                        if let Ok(actual) = dunce::canonicalize(&dir)
                            && actual != dir
                            && actual.is_dir()
                        {
                            next.watch.as_mut().unwrap().arm(&actual, false)?;
                            next.layout_dirs.insert(actual.clone());
                            for entry in fs::read_dir(&actual)? {
                                let entry = entry?;
                                if entry.file_type()?.is_dir() {
                                    next.cover(&entry.path().join("main.rs"))?;
                                }
                            }
                        }
                    }
                }
                next.target_layouts.insert(root.clone(), targets);
            }
        }
        for path in &self.graph_files {
            ctx.check()?;
            if !next.graph.contains_key(path) {
                Self::record_graph(&mut next, path)?;
            }
        }
        // Resolve includes from the exact config bytes saved in this snapshot.
        // Missing optional includes must also invalidate when they appear.
        let mut pending: Vec<_> = self
            .graph_files
            .iter()
            .filter(|p| p.ends_with("config") || p.ends_with("config.toml"))
            .cloned()
            .collect();
        let mut expanded = BTreeSet::new();
        while let Some(path) = pending.pop() {
            ctx.check()?;
            let Some(config) = next
                .graph
                .get(&path)
                .and_then(Option::as_ref)
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .and_then(|text| text.parse::<toml::Table>().ok())
            else {
                continue;
            };
            let Some(includes) = config.get("include").and_then(|v| v.as_array()) else {
                continue;
            };
            // A config symlink can have different relative includes at each
            // location. Resolve the parent while preserving the lexical filename.
            let Some(base) = path.parent().and_then(|p| dunce::canonicalize(p).ok()) else {
                continue;
            };
            if !expanded.insert(base.join(path.file_name().context("missing config filename")?)) {
                continue;
            }
            for item in includes {
                if let Some(name) = item.as_str().or_else(|| item.get("path")?.as_str()) {
                    let included = path.with_file_name(name);
                    if !next.graph.contains_key(&included) {
                        Self::record_graph(&mut next, &included)?;
                    }
                    pending.push(included);
                }
            }
        }
        Ok(next)
    }

    fn scan(&self, ctx: &Request<'_>) -> Result<Snapshot> {
        self.scan_modules(self.scan_files(ctx)?, ctx)
    }

    fn scan_modules(&self, mut next: Snapshot, ctx: &Request<'_>) -> Result<Snapshot> {
        for path in &self.extra_sources {
            if !next.rust.contains_key(path) {
                Self::record_source(&mut next, path)?;
            }
            if self.host_targets.contains(path) {
                self.module_tree(path, true, &mut next, ctx)?;
            }
            if self.target_targets.contains(path) || !self.host_targets.contains(path) {
                self.module_tree(path, false, &mut next, ctx)?;
            }
        }
        Ok(next)
    }

    fn module_tree(
        &self,
        target: &Path,
        host: bool,
        next: &mut Snapshot,
        ctx: &Request<'_>,
    ) -> Result<()> {
        enum Step {
            Enter(PathBuf, PathBuf),
            Leave(PathBuf),
        }
        let features = self.features.get(target).cloned().unwrap_or_default();
        let mut work = vec![Step::Enter(
            target.into(),
            target.parent().context("target parent")?.into(),
        )];
        let mut ancestors = BTreeSet::new();
        while let Some(step) = work.pop() {
            ctx.check()?;
            let (file, base) = match step {
                Step::Enter(file, base) => (file, base),
                Step::Leave(file) => {
                    ancestors.remove(&file);
                    continue;
                }
            };
            next.cover(&file)?;
            let actual = dunce::canonicalize(&file).ok();
            let Some(actual) = actual else { continue };
            if ancestors.contains(&actual) {
                continue;
            }
            let context = ModuleContext {
                host,
                file,
                base,
                features: features.clone(),
            };
            if next
                .edges
                .get(&actual)
                .is_some_and(|contexts| contexts.contains_key(&context))
            {
                continue;
            }
            if !next.rust.contains_key(&actual) {
                Self::record_source(next, &actual)?;
            }
            let previous = self
                .snapshot
                .edges
                .get(&actual)
                .and_then(|c| c.get(&context));
            let children = if previous.is_some()
                && next.rust.get(&actual) == self.snapshot.rust.get(&actual)
            {
                previous.cloned()
            } else {
                crate::files::read_text(&actual)
                    .ok()
                    .and_then(|source| {
                        self.configuration.children(
                            &source,
                            &context.file,
                            &context.base,
                            host,
                            &features,
                        )
                    })
                    .or_else(|| previous.cloned())
            }
            .unwrap_or_default();
            ancestors.insert(actual.clone());
            work.push(Step::Leave(actual.clone()));
            work.extend(
                children
                    .iter()
                    .cloned()
                    .map(|(file, base)| Step::Enter(file, base)),
            );
            next.edges
                .entry(actual)
                .or_default()
                .insert(context, children);
        }
        Ok(())
    }

    fn edges_changed(config: &Configuration, snapshot: &Snapshot, path: &Path) -> bool {
        let Some(contexts) = snapshot.edges.get(path) else {
            return false;
        };
        let Ok(source) = crate::files::read_text(path) else {
            return false;
        };
        contexts.iter().any(|(context, previous)| {
            config
                .children(
                    &source,
                    &context.file,
                    &context.base,
                    context.host,
                    &context.features,
                )
                .is_some_and(|children| children != *previous)
        })
    }

    fn cache_tag(path: &Path) -> bool {
        read_bytes(path)
            .is_ok_and(|b| b.starts_with(b"Signature: 8a477f597d28d172789f06886806bc55"))
    }

    fn record_graph(snapshot: &mut Snapshot, path: &Path) -> Result<()> {
        snapshot.cover(path)?;
        snapshot.graph.insert(path.into(), read_bytes(path).ok());
        Ok(())
    }

    fn record_source(snapshot: &mut Snapshot, path: &Path) -> Result<()> {
        snapshot.cover(path)?;
        if let Ok(m) = fs::metadata(path)
            && m.is_file()
        {
            snapshot.rust.insert(path.into(), Stamp::of(path, &m));
        }
        Ok(())
    }

    pub fn changes(&mut self, ctx: &Request<'_>) -> Result<Changes> {
        if self.incomplete && Self::project(&self.workspace, ctx).is_some() {
            return Ok(Changes::Reload);
        }
        if let Some(last) = self.retry_locked.as_mut()
            && last.elapsed() >= std::time::Duration::from_secs(2)
        {
            *last = std::time::Instant::now();
            if crate::cargo_project::metadata(ctx, &self.workspace, "--locked").is_ok() {
                return Ok(Changes::Reload);
            }
        }
        let events = self
            .snapshot
            .watch
            .as_ref()
            .context("source watcher not initialized")?
            .take();
        // Rebuild the engine after event loss: even a source with an unchanged
        // stamp may have changed, and registrations can have been invalidated.
        if events.rescan {
            return Ok(Changes::Reload);
        }
        let mut changed = Vec::new();
        for (path, structural) in events.paths {
            ctx.check()?;
            if self.snapshot.graph.contains_key(&path)
                || self.snapshot.cache_tags.contains_key(&path)
            {
                return self.rescan(ctx);
            }
            if let Some(old) = self.snapshot.rust.get(&path) {
                if structural || path.is_symlink() {
                    return self.rescan(ctx);
                }
                let Ok(meta) = fs::metadata(&path) else {
                    return self.rescan(ctx);
                };
                let stamp = Stamp::of(&path, &meta);
                if *old != stamp {
                    // inotify can report a shared inode under just one of its
                    // tracked names. Refresh all aliases in that case.
                    #[cfg(target_os = "linux")]
                    if std::os::unix::fs::MetadataExt::nlink(&meta) > 1 {
                        return self.rescan(ctx);
                    }
                    if Self::edges_changed(&self.configuration, &self.snapshot, &path) {
                        return self.rescan(ctx);
                    }
                    changed.push((path, stamp));
                }
            } else if self.snapshot.interests.contains(&path)
                || self.snapshot.dirs.contains(&path)
                || path
                    .parent()
                    .is_some_and(|p| self.snapshot.layout_dirs.contains(p))
                || path
                    .parent()
                    .is_some_and(|p| self.snapshot.dirs.contains(p))
                    && (structural
                        || path.is_dir()
                        || path.is_symlink()
                        || path.ends_with("Cargo.toml")
                        || path.extension().is_some_and(|ext| ext == "rs"))
            {
                return self.rescan(ctx);
            }
        }
        let changed = changed
            .into_iter()
            .map(|(p, stamp)| {
                self.snapshot.rust.insert(p.clone(), stamp);
                p
            })
            .collect();
        Ok(Changes::Files {
            changed,
            removed: Vec::new(),
        })
    }

    fn rescan(&mut self, ctx: &Request<'_>) -> Result<Changes> {
        if self
            .roots
            .iter()
            .any(|root| dunce::canonicalize(root).as_ref().ok() != Some(root))
        {
            return Ok(Changes::Reload);
        }
        if self
            .aliases
            .iter()
            .any(|(p, old)| dunce::canonicalize(p).ok().as_ref() != Some(old))
        {
            return Ok(Changes::Reload);
        }
        let next = self.scan(ctx)?;
        if next.target_layouts != self.snapshot.target_layouts
            || next.graph != self.snapshot.graph
            || next.module_links != self.snapshot.module_links
            || next.linked_layouts != self.snapshot.linked_layouts
        {
            return Ok(Changes::Reload);
        }
        let changed = next
            .rust
            .iter()
            .filter(|(path, s)| self.snapshot.rust.get(*path) != Some(s))
            .map(|(path, _)| path.clone())
            .collect();
        let removed = self
            .snapshot
            .rust
            .keys()
            .filter(|p| !next.rust.contains_key(*p))
            .cloned()
            .collect();
        self.snapshot = next;
        Ok(Changes::Files { changed, removed })
    }
}

#[cfg(test)]
mod cross_target_tests {
    use super::*;

    #[test]
    fn host_tools_and_target_modules_use_distinct_cfgs() -> Result<()> {
        let tmp = std::env::temp_dir().join(format!("glancer-cross-cfg-{}", std::process::id()));
        fs::create_dir(&tmp)?;
        let result = (|| {
            let root = tmp.join("project");
            fs::create_dir_all(root.join("src"))?;
            fs::write(
                root.join("Cargo.toml"),
                "[workspace]\n[package]\nname='cfg_test'\nversion='0.1.0'\nedition='2021'\n",
            )?;
            fs::write(
                root.join("build.rs"),
                "#[cfg(not(target_arch=\"wasm32\"))] #[path=\"../host.rs\"] mod host;\n#[cfg(target_arch=\"wasm32\")] #[path=\"../wrong.rs\"] mod wrong;\nfn main() {}",
            )?;
            fs::write(
                root.join("src/lib.rs"),
                "#[cfg(target_arch=\"wasm32\")] #[path=\"../../target.rs\"] mod target;\n#[cfg(not(target_arch=\"wasm32\"))] #[path=\"../../wrong.rs\"] mod wrong;",
            )?;
            for file in ["host.rs", "target.rs", "wrong.rs"] {
                fs::write(tmp.join(file), "")?;
            }
            let mut ctx = Request::new(crate::request::LIMIT, || false);
            ctx.analysis
                .to_mut()
                .insert("CARGO_BUILD_TARGET".into(), "wasm32-unknown-unknown".into());
            let sources = Sources::new(&dunce::canonicalize(&root)?, &ctx)?;
            for (name, expected) in [("host.rs", true), ("target.rs", true), ("wrong.rs", false)] {
                assert_eq!(
                    sources.external_source(&dunce::canonicalize(tmp.join(name))?),
                    expected,
                    "{name}"
                );
            }
            Ok(())
        })();
        fs::remove_dir_all(tmp)?;
        result
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;
    use std::time::Duration;

    use super::*;

    #[test]
    fn source_snapshot_handles_external_aliases_and_cargo_caches() -> Result<()> {
        fn wait_for(
            sources: &mut Sources,
            ctx: &Request<'_>,
            expected: impl Fn(Changes) -> bool,
        ) -> Result<()> {
            loop {
                if expected(sources.changes(ctx)?) {
                    return Ok(());
                }
                ctx.pause(Duration::from_millis(5))?;
            }
        }
        let tmp = std::env::temp_dir().join(format!("glancer-source-test-{}", std::process::id()));
        fs::create_dir(&tmp)?;
        let tmp = dunce::canonicalize(tmp)?;
        let result = (|| -> Result<()> {
            let root = tmp.join("package");
            let src = root.join("src");
            let target = root.join("target");
            fs::create_dir_all(&src)?;
            fs::create_dir_all(target.join("debug/build"))?;
            fs::write(
                target.join("CACHEDIR.TAG"),
                "Signature: 8a477f597d28d172789f06886806bc55\n",
            )?;
            let generated = target.join("debug/build/old.rs");
            fs::write(&generated, "")?;
            let module = src.join("module.rs");
            fs::write(&module, "pub struct Old;")?;
            let config = tmp.join("config.toml");
            let ctx = Request::new(Duration::from_secs(30), || false);
            let mut sources = Sources {
                workspace: root.clone(),
                roots: BTreeSet::from([root]),
                graph_files: BTreeSet::from([config.clone()]),
                target_dir: tmp.join("custom-build"),
                ..Sources::default()
            };
            sources.snapshot = sources.scan(&ctx)?;
            assert!(sources.snapshot.watch.is_some());
            assert!(!sources.tracks(&generated));
            fs::write(generated, "pub struct Noise;")?;
            assert!(
                matches!(sources.changes(&ctx)?, Changes::Files {changed, removed}
                if changed.is_empty() && removed.is_empty())
            );

            let target_dir = sources.target_dir.clone();
            sources.extra_sources.insert(module.clone());
            let sibling = src.join("sibling.rs");
            fs::write(&sibling, "pub struct Sibling;")?;
            for overlap in [&src, src.parent().unwrap()] {
                sources.target_dir = overlap.to_owned();
                assert!(sources.scan(&ctx)?.rust.contains_key(&sibling));
            }
            sources.target_dir = target_dir;
            sources.extra_sources.remove(&module);
            sources.snapshot = sources.scan(&ctx)?;

            let alias = tmp.join("alias.rs");
            fs::hard_link(&module, &alias)?;
            sources.changes(&ctx)?;
            // Linux registers file inodes as well as directory entries.
            let write_path = if cfg!(target_os = "linux") {
                &alias
            } else {
                &module
            };
            fs::write(write_path, "pub struct New;")?;
            wait_for(
                &mut sources,
                &ctx,
                |c| matches!(c, Changes::Files {changed, ..} if changed.contains(&module)),
            )?;

            // The old inode survives this atomic save through its external alias.
            let replacement = src.join(".editor-save");
            fs::write(&replacement, "pub struct Replacement;")?;
            fs::rename(replacement, &module)?;
            wait_for(
                &mut sources,
                &ctx,
                |c| matches!(c, Changes::Files {changed, ..} if changed.contains(&module)),
            )?;
            fs::write(alias, "pub struct Obsolete;")?;
            assert!(
                matches!(sources.changes(&ctx)?, Changes::Files {changed, ..} if changed.is_empty())
            );
            fs::write(&module, "pub struct Updated;")?;
            wait_for(
                &mut sources,
                &ctx,
                |c| matches!(c, Changes::Files {changed, ..} if changed.contains(&module)),
            )?;

            let missing = tmp.join("eventual.rs");
            let linked = src.join("linked.rs");
            symlink(&missing, &linked)?;
            sources.changes(&ctx)?;
            fs::write(missing, "pub struct Linked;")?;
            wait_for(
                &mut sources,
                &ctx,
                |c| matches!(c, Changes::Files {changed, ..} if changed.contains(&linked)),
            )?;
            let outside = tmp.join("unrelated");
            fs::create_dir(&outside)?;
            symlink(&outside, src.join("shared"))?;
            let manifest = outside.join("Cargo.toml");
            fs::write(&manifest, "[workspace]")?;
            sources.extra_sources.insert(module.clone());
            sources.snapshot = sources.scan(&ctx)?;
            fs::write(manifest, "[workspace]\n# unrelated edit")?;
            assert!(matches!(sources.changes(&ctx)?, Changes::Files { .. }));
            fs::write(&config, "include = ['layer.toml']")?;
            fs::write(
                tmp.join("layer.toml"),
                "include = [{path='optional.toml', optional=true}]",
            )?;
            wait_for(&mut sources, &ctx, |c| matches!(c, Changes::Reload))?;
            sources.snapshot = sources.scan(&ctx)?;
            fs::write(tmp.join("optional.toml"), "[net]\noffline=true")?;
            wait_for(&mut sources, &ctx, |c| matches!(c, Changes::Reload))?;
            sources.snapshot = sources.scan(&ctx)?;
            fs::write(tmp.join("optional.toml"), "include = ['config.toml']")?;
            wait_for(&mut sources, &ctx, |c| matches!(c, Changes::Reload))?;
            sources.snapshot = sources.scan(&ctx)?;
            fs::write(&config, "[net]\noffline = true")?;
            wait_for(&mut sources, &ctx, |c| matches!(c, Changes::Reload))?;
            Ok(())
        })();
        fs::remove_dir_all(tmp)?;
        result
    }
}
