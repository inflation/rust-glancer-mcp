//! Inputs for a live language-server generation. Cargo describes local package
//! roots; a snapshot taken before launch distinguishes its graph from later saves.
#[cfg(all(target_os = "linux", feature = "source-watch"))]
mod watch;
#[cfg(all(target_os = "linux", feature = "source-watch"))]
use watch::{Pending, SourceWatch};

mod module_graph;
mod project;

use crate::{
    files::{Stamp, read_bytes},
    request::Request,
};
use anyhow::{Context, Result};
use module_graph::Configuration;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Ord, PartialOrd, Eq, PartialEq)]
struct ModuleContext {
    file: PathBuf,
    base: PathBuf,
    features: BTreeSet<String>,
}
type Children = Vec<(PathBuf, PathBuf)>;

#[derive(Default)]
struct Snapshot {
    // Directory stamps are recorded before enumeration. A concurrent rename
    // therefore forces another discovery on the following query.
    dirs: BTreeMap<PathBuf, Stamp>,
    graph: BTreeMap<PathBuf, Option<Vec<u8>>>,
    cache_tags: BTreeMap<PathBuf, bool>,
    #[cfg(all(target_os = "linux", feature = "source-watch"))]
    watch: Option<SourceWatch>,
    #[cfg(all(target_os = "linux", feature = "source-watch"))]
    polled_graph: Vec<PathBuf>,
    #[cfg(all(target_os = "linux", feature = "source-watch"))]
    missing_candidates: BTreeSet<PathBuf>,
    rust: BTreeMap<PathBuf, Stamp>,
    missing_links: Vec<PathBuf>,
    foreign: BTreeSet<PathBuf>,
    edges: BTreeMap<PathBuf, BTreeMap<ModuleContext, Children>>,
    external_modules: BTreeMap<PathBuf, Option<PathBuf>>,
    linked_layouts: BTreeMap<PathBuf, Vec<PathBuf>>,
    module_links: BTreeMap<PathBuf, Option<PathBuf>>,
    #[cfg(all(target_os = "linux", feature = "source-watch"))]
    reconciled: Option<std::time::Instant>,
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
                && sources
                    .snapshot
                    .graph
                    .iter()
                    .all(|(p, bytes)| read_bytes(p).ok() == *bytes)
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
        if self.is_rust_source(path) {
            return true;
        }
        self.snapshot
            .module_links
            .values()
            .flatten()
            .any(|target| path == target || (self.tracks(path) && path.starts_with(target)))
    }

    fn module_target(link: &Path) -> Option<PathBuf> {
        dunce::canonicalize(link).ok().filter(|target| {
            target.is_dir() || (link.extension().is_some_and(|ext| ext == "rs") && target.is_file())
        })
    }

    fn scan(&self, ctx: &Request<'_>) -> Result<Snapshot> {
        let mut next = Snapshot::default();
        #[cfg(all(target_os = "linux", feature = "source-watch"))]
        {
            next.watch = SourceWatch::new().ok();
            next.reconciled = Some(std::time::Instant::now());
        }
        let caches = crate::cargo_project::cache_roots(&self.workspace, ctx)?;
        let mut dirs: Vec<_> = self.roots.iter().cloned().collect();
        let mut seen = BTreeSet::new();
        let mut source_dirs: BTreeSet<PathBuf> = self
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
            #[cfg(all(target_os = "linux", feature = "source-watch"))]
            if let Some(watch) = &mut next.watch
                && watch.arm(&dir).is_err()
            {
                next.watch = None;
            }
            // Roots are canonical and read_dir only schedules real directories.
            // Reuse this stat for the stamp and skip a child replaced by a link.
            let Ok(m) = fs::symlink_metadata(&dir) else {
                continue;
            };
            if !m.is_dir() {
                continue;
            }
            next.dirs.insert(dir.clone(), Stamp::of(&dir, &m));
            // Cargo may list a member below an independent fixture. Known package
            // roots are also scheduled separately, so skipping this subtree is safe.
            if !self.roots.contains(&dir) && dir.join("Cargo.toml").is_file() {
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
                        Self::record_graph(&mut next, &dir.join("Cargo.toml"));
                    }
                }
                next.foreign.insert(dir);
                continue;
            }
            // Cargo may use a custom target directory while old build outputs
            // remain in target/. A Cargo cache tag distinguishes those from source.
            if build_cache {
                let tag = dir.join("CACHEDIR.TAG");
                #[cfg(all(target_os = "linux", feature = "source-watch"))]
                if let Some(watch) = &mut next.watch
                    && (tag.is_symlink() || (tag.exists() && watch.arm_file(&tag).is_err()))
                {
                    next.watch = None;
                }
                let cache = Self::cache_tag(&tag);
                next.cache_tags.insert(tag, cache);
                if cache {
                    continue;
                }
            }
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
                    if let Some(target) = target.filter(|p| p.is_dir()) {
                        source_dirs.insert(target.clone());
                        dirs.push(target);
                        continue;
                    }
                }
                if kind.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|s| s == "rs") {
                    Self::record_source(&mut next, &path);
                    if kind.is_symlink() && !next.rust.contains_key(&path) {
                        next.missing_links.push(path);
                    }
                }
            }
        }
        // An empty linked examples/ directory has no targets in Cargo
        // metadata yet. Its first target can appear
        // outside every watched source directory without a local event.
        for root in &self.roots {
            if let Ok((targets, true)) = crate::workspace::inferred_targets(root, true) {
                next.linked_layouts.insert(root.clone(), targets);
            }
        }
        for path in &self.graph_files {
            if !next.graph.contains_key(path) {
                Self::record_graph(&mut next, path);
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
                        Self::record_graph(&mut next, &included);
                    }
                    pending.push(included);
                }
            }
        }
        #[cfg(all(target_os = "linux", feature = "source-watch"))]
        if !self.roots.iter().all(|root| next.dirs.contains_key(root)) {
            next.watch = None;
        }
        for path in &self.extra_sources {
            if !next.rust.contains_key(path) {
                Self::record_source(&mut next, path);
            }
            self.module_tree(path, &mut next, ctx)?;
        }
        Ok(next)
    }

    fn module_tree(&self, target: &Path, next: &mut Snapshot, ctx: &Request<'_>) -> Result<()> {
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
            // Watch the nearest existing ancestor of missing candidates. Directory
            // creation triggers discovery before any descendants need their own watch.
            #[cfg(all(target_os = "linux", feature = "source-watch"))]
            if let Some(watch) = &mut next.watch
                && let Some(parent) = file.ancestors().skip(1).find(|p| p.is_dir())
            {
                let linked = parent.ancestors().any(Path::is_symlink) || file.is_symlink();
                if linked
                    || dunce::canonicalize(parent).map_or(true, |dir| {
                        if file.parent() == Some(parent)
                            && let Some(name) = file.file_name()
                        {
                            next.missing_candidates.insert(dir.join(name));
                        }
                        !next.dirs.contains_key(&dir) && watch.arm(&dir).is_err()
                    })
                {
                    next.watch = None;
                }
            }
            let actual = dunce::canonicalize(&file).ok();
            next.external_modules.insert(file.clone(), actual.clone());
            let Some(actual) = actual else { continue };
            if ancestors.contains(&actual) {
                continue;
            }
            let context = ModuleContext {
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
                Self::record_source(next, &actual);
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
                .children(&source, &context.file, &context.base, &context.features)
                .is_some_and(|children| children != *previous)
        })
    }

    fn cache_tag(path: &Path) -> bool {
        read_bytes(path)
            .is_ok_and(|b| b.starts_with(b"Signature: 8a477f597d28d172789f06886806bc55"))
    }

    fn record_graph(snapshot: &mut Snapshot, path: &Path) {
        #[cfg(all(target_os = "linux", feature = "source-watch"))]
        if let Some(watch) = &mut snapshot.watch {
            let covered =
                path.parent().is_some_and(|p| snapshot.dirs.contains_key(p)) && !path.is_symlink();
            if !covered {
                snapshot.polled_graph.push(path.into());
            } else if path.exists() && watch.arm_file(path).is_err() {
                snapshot.watch = None;
            }
        }
        snapshot.graph.insert(path.into(), read_bytes(path).ok());
    }

    fn record_source(snapshot: &mut Snapshot, path: &Path) {
        // Arm before sampling so a write between stat and registration is visible.
        #[cfg(all(target_os = "linux", feature = "source-watch"))]
        if let Some(watch) = &mut snapshot.watch
            && (path.is_symlink() || watch.arm_file(path).is_err())
        {
            snapshot.watch = None;
        }
        if let Ok(m) = fs::metadata(path)
            && m.is_file()
        {
            snapshot.rust.insert(path.into(), Stamp::of(path, &m));
        }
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
        if self
            .aliases
            .iter()
            .any(|(path, old)| dunce::canonicalize(path).as_ref().ok() != Some(old))
        {
            return Ok(Changes::Reload);
        }
        if self
            .snapshot
            .module_links
            .iter()
            .any(|(link, old)| Self::module_target(link) != *old)
        {
            return Ok(Changes::Reload);
        }
        for (root, previous) in &self.snapshot.linked_layouts {
            ctx.check()?;
            if !crate::workspace::inferred_targets(root, true)
                .is_ok_and(|(targets, linked)| linked && targets == *previous)
            {
                return Ok(Changes::Reload);
            }
        }
        if self.snapshot.missing_links.iter().any(|p| p.is_file()) {
            return self.rescan(ctx);
        }
        #[cfg(all(target_os = "linux", feature = "source-watch"))]
        if let Some(watch) = &mut self.snapshot.watch
            && self
                .snapshot
                .reconciled
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(2))
        {
            match watch.pending() {
                Pending::Files(paths) => {
                    for path in &self.snapshot.polled_graph {
                        if read_bytes(path).ok() != self.snapshot.graph[path] {
                            return Ok(Changes::Reload);
                        }
                    }
                    let mut changed = Vec::new();
                    for path in paths {
                        if self.snapshot.cache_tags.contains_key(&path)
                            || self.snapshot.graph.contains_key(&path)
                            || path.ends_with("Cargo.toml")
                        {
                            return self.rescan(ctx);
                        }
                        if !self.snapshot.rust.contains_key(&path) {
                            if self.snapshot.missing_candidates.contains(&path) {
                                return self.rescan(ctx);
                            }
                            // Editors commonly create a temporary sibling before renaming it.
                            if path.extension().is_none_or(|ext| ext != "rs") && !path.is_symlink()
                            {
                                continue;
                            }
                            return self.rescan(ctx);
                        }
                        // Bind the current inode before sampling, including when an
                        // editor has renamed a temporary file over the original.
                        if watch.arm_file(&path).is_err() {
                            return self.rescan(ctx);
                        }
                        let Ok(meta) = fs::symlink_metadata(&path) else {
                            return self.rescan(ctx);
                        };
                        if !meta.is_file() {
                            return self.rescan(ctx);
                        }
                        let stamp = Stamp::of(&path, &meta);
                        if self.snapshot.rust[&path] != stamp {
                            changed.push((path, stamp));
                        }
                    }
                    if changed
                        .iter()
                        .any(|(p, _)| Self::edges_changed(&self.configuration, &self.snapshot, p))
                    {
                        return self.rescan(ctx);
                    }
                    let changed = changed
                        .into_iter()
                        .map(|(path, stamp)| {
                            self.snapshot.rust.insert(path.clone(), stamp);
                            path
                        })
                        .collect();
                    return Ok(Changes::Files {
                        changed,
                        removed: Vec::new(),
                    });
                }
                Pending::Rescan => return self.rescan(ctx),
            }
        }
        for (file, previous) in &self.snapshot.external_modules {
            ctx.check()?;
            let actual = dunce::canonicalize(file).ok();
            if actual != *previous
                || actual.as_ref().is_some_and(|p| {
                    fs::metadata(p).ok().map(|m| Stamp::of(p, &m)).as_ref()
                        != self.snapshot.rust.get(p)
                        && Self::edges_changed(&self.configuration, &self.snapshot, p)
                })
            {
                return self.rescan(ctx);
            }
        }
        // With the same directory entries, compare the known files in place.
        // Unix ctime detects replacements and writes with restored mtimes.
        if self.snapshot.dirs.iter().all(|(p, s)| {
            #[cfg(windows)]
            if !s.has_identity() {
                return false;
            }
            fs::metadata(p).is_ok_and(|m| Stamp::of(p, &m) == *s)
        }) && self
            .roots
            .iter()
            .all(|p| self.snapshot.dirs.contains_key(p))
            && self
                .extra_sources
                .iter()
                .all(|p| self.snapshot.rust.contains_key(p))
        {
            if self
                .snapshot
                .cache_tags
                .iter()
                .any(|(tag, previous)| Self::cache_tag(tag) != *previous)
            {
                return self.rescan(ctx);
            }
            for (path, previous) in &self.snapshot.graph {
                if read_bytes(path).ok() != *previous {
                    return Ok(Changes::Reload);
                }
            }
            let mut changed = Vec::new();
            let mut missing = false;
            for (i, (path, stamp)) in self.snapshot.rust.iter_mut().enumerate() {
                if i % 128 == 0 {
                    ctx.check()?;
                }
                let Ok(meta) = fs::metadata(path) else {
                    missing = true;
                    break;
                };
                let next = Stamp::of(path, &meta);
                if *stamp != next {
                    changed.push((path.clone(), next));
                }
            }
            if !missing {
                // Only commit stamps sampled above. A save between sampling and
                // synchronization must remain visible to the next request.
                let changed = changed
                    .into_iter()
                    .map(|(path, stamp)| {
                        self.snapshot.rust.insert(path.clone(), stamp);
                        path
                    })
                    .collect();
                #[cfg(all(target_os = "linux", feature = "source-watch"))]
                {
                    self.snapshot.reconciled = Some(std::time::Instant::now());
                }
                return Ok(Changes::Files {
                    changed,
                    removed: Vec::new(),
                });
            }
        }
        self.rescan(ctx)
    }

    fn rescan(&mut self, ctx: &Request<'_>) -> Result<Changes> {
        if self
            .roots
            .iter()
            .any(|root| dunce::canonicalize(root).as_ref().ok() != Some(root))
        {
            return Ok(Changes::Reload);
        }
        // A failed rebuild must not reuse a queue whose triggering event was drained.
        #[cfg(all(target_os = "linux", feature = "source-watch"))]
        {
            self.snapshot.watch = None;
            self.snapshot.reconciled = None;
        }
        let next = self.scan(ctx)?;
        if next.graph != self.snapshot.graph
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{os::unix::fs::symlink, time::Duration};

    #[test]
    fn source_snapshot_handles_external_aliases_and_cargo_caches() -> Result<()> {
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
            let ctx = Request::new(Duration::from_secs(10), || false);
            let mut sources = Sources {
                workspace: root.clone(),
                roots: BTreeSet::from([root]),
                graph_files: BTreeSet::from([config.clone()]),
                target_dir: tmp.join("custom-build"),
                ..Sources::default()
            };
            sources.snapshot = sources.scan(&ctx)?;
            #[cfg(all(target_os = "linux", feature = "source-watch"))]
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
            fs::write(&alias, "pub struct New;")?;
            assert!(
                matches!(sources.changes(&ctx)?, Changes::Files {changed, ..} if changed.contains(&module))
            );

            // The old inode survives this atomic save through its external alias.
            let replacement = src.join(".editor-save");
            fs::write(&replacement, "pub struct Replacement;")?;
            fs::rename(replacement, &module)?;
            assert!(
                matches!(sources.changes(&ctx)?, Changes::Files {changed, ..} if changed.contains(&module))
            );
            fs::write(alias, "pub struct Obsolete;")?;
            assert!(
                matches!(sources.changes(&ctx)?, Changes::Files {changed, ..} if changed.is_empty())
            );
            fs::write(&module, "pub struct Updated;")?;
            assert!(
                matches!(sources.changes(&ctx)?, Changes::Files {changed, ..} if changed.contains(&module))
            );

            let missing = tmp.join("eventual.rs");
            let linked = src.join("linked.rs");
            symlink(&missing, &linked)?;
            sources.changes(&ctx)?;
            fs::write(missing, "pub struct Linked;")?;
            assert!(
                matches!(sources.changes(&ctx)?, Changes::Files {changed, ..} if changed.contains(&linked))
            );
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
            assert!(matches!(sources.changes(&ctx)?, Changes::Reload));
            sources.snapshot = sources.scan(&ctx)?;
            fs::write(tmp.join("optional.toml"), "[net]\noffline=true")?;
            assert!(matches!(sources.changes(&ctx)?, Changes::Reload));
            sources.snapshot = sources.scan(&ctx)?;
            fs::write(tmp.join("optional.toml"), "include = ['config.toml']")?;
            assert!(matches!(sources.changes(&ctx)?, Changes::Reload));
            sources.snapshot = sources.scan(&ctx)?;
            fs::write(&config, "[net]\noffline = true")?;
            assert!(matches!(sources.changes(&ctx)?, Changes::Reload));
            Ok(())
        })();
        fs::remove_dir_all(tmp)?;
        result
    }
}
