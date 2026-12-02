//! Capture Cargo package ownership, target paths and graph inputs for one engine generation.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Result;

use super::{Configuration, Sources};
use crate::cargo_project::metadata;
use crate::files::read_bytes;
use crate::request::Request;

impl Sources {
    pub(super) fn project(root: &Path, ctx: &Request<'_>) -> Option<serde_json::Value> {
        if let Ok(meta) = metadata(ctx, root, "--locked") {
            return Some(meta);
        }
        let mut meta = metadata(ctx, root, "--no-deps").ok()?;
        // Cargo omits target declarations for dependencies under --no-deps.
        let packages = meta["packages"].as_array_mut()?;
        let mut seen: BTreeSet<PathBuf> = packages
            .iter()
            .filter_map(|p| Some(Path::new(p["manifest_path"].as_str()?).parent()?.to_owned()))
            .collect();
        let mut index = 0;
        while index < packages.len() {
            let deps: Vec<_> = packages[index]["dependencies"]
                .as_array()?
                .iter()
                .filter_map(|d| d["path"].as_str().map(PathBuf::from))
                .collect();
            index += 1;
            for dir in deps {
                ctx.check().ok()?;
                let dir = dunce::canonicalize(dir).ok();
                let Some(dir) = dir.filter(|p| seen.insert(p.clone())) else {
                    continue;
                };
                if let Ok(local) = metadata(ctx, &dir, "--no-deps")
                    && let Some(pkg) = local["packages"].as_array()?.iter().find(|p| {
                        p["manifest_path"]
                            .as_str()
                            .and_then(|p| dunce::canonicalize(p).ok())
                            .as_ref()
                            == Some(&dir.join("Cargo.toml"))
                    })
                {
                    packages.push(pkg.clone());
                }
            }
        }
        Some(meta)
    }

    pub(super) fn capture(
        root: &Path,
        ctx: &Request<'_>,
        project: Option<&serde_json::Value>,
    ) -> Result<Self> {
        let manifest = read_bytes(&root.join("Cargo.toml"))
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .and_then(|s| s.parse::<toml::Table>().ok());
        let patterns = |key: &str| -> Vec<glob::Pattern> {
            manifest
                .as_ref()
                .and_then(|doc| doc.get("workspace")?.get(key)?.as_array())
                .into_iter()
                .flatten()
                .filter_map(|v| glob::Pattern::new(v.as_str()?.trim_end_matches('/')).ok())
                .collect()
        };
        let mut this = Self {
            workspace: root.into(),
            member_patterns: patterns("members"),
            excluded_patterns: patterns("exclude"),
            graph_files: BTreeSet::from([root.join("Cargo.toml"), root.join("Cargo.lock")]),
            incomplete: project.is_none(),
            retry_locked: (root.join("Cargo.lock").is_file()
                && project.is_some_and(|p| p["resolve"].is_null()))
            .then(std::time::Instant::now),
            target_dir: root.join("target"),
            ..Self::default()
        };
        this.add_root(root);
        // Discovery remains available in a workspace with incomplete offline metadata.
        if let Some(project) = project {
            if let Some(dir) = project["target_directory"].as_str() {
                this.target_dir = dir.into();
            }
            let enabled: BTreeMap<_, _> = project["resolve"]["nodes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|node| {
                    Some((
                        node["id"].as_str()?,
                        node["features"]
                            .as_array()?
                            .iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect::<BTreeSet<_>>(),
                    ))
                })
                .collect();
            for pkg in project["packages"].as_array().into_iter().flatten() {
                if !pkg["source"].is_null() {
                    if let Some(owner) = pkg["manifest_path"]
                        .as_str()
                        .and_then(|p| Path::new(p).parent())
                        .and_then(|p| dunce::canonicalize(p).ok())
                    {
                        this.cached_packages.insert(owner);
                    }
                    this.cached_targets.extend(
                        pkg["targets"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|target| {
                                dunce::canonicalize(target["src_path"].as_str()?).ok()
                            }),
                    );
                    continue;
                }
                if let Some(dir) = pkg["manifest_path"]
                    .as_str()
                    .and_then(|p| Path::new(p).parent())
                {
                    this.add_package(dir);
                    if let Ok(actual) = dunce::canonicalize(dir) {
                        this.local_packages.insert(actual);
                    }
                }
                for dep in pkg["dependencies"].as_array().into_iter().flatten() {
                    if let Some(dir) = dep["path"].as_str() {
                        this.add_package(Path::new(dir));
                    }
                }
                let member = this.workspace_target.is_none()
                    && project["workspace_members"]
                        .as_array()
                        .is_some_and(|members| members.contains(&pkg["id"]));
                for target in pkg["targets"].as_array().into_iter().flatten() {
                    if let Some(path) = target["src_path"].as_str() {
                        let path = Path::new(path);
                        if member && this.workspace_target.is_none() {
                            this.workspace_target = Some(path.into());
                        }
                        if let Some(parent) = path.parent()
                            && let Ok(actual) = dunce::canonicalize(parent)
                            && actual != parent
                            && !parent
                                .components()
                                .any(|c| c == std::path::Component::ParentDir)
                            && this.roots.iter().any(|r| parent.starts_with(r))
                        {
                            this.add_root(parent);
                        }
                        let actual = dunce::canonicalize(path).unwrap_or_else(|_| path.into());
                        if actual != path {
                            this.aliases.insert(path.into(), actual.clone());
                        }
                        if let Some(features) = enabled.get(pkg["id"].as_str().unwrap_or_default())
                        {
                            this.features
                                .entry(actual.clone())
                                .or_default()
                                .extend(features.clone());
                        }
                        let host = target["kind"].as_array().is_some_and(|kinds| {
                            kinds
                                .iter()
                                .any(|kind| kind == "custom-build" || kind == "proc-macro")
                        });
                        if host {
                            this.host_targets.insert(actual.clone());
                        } else {
                            this.target_targets.insert(actual.clone());
                        }
                        this.extra_sources.insert(actual);
                    }
                }
            }
        }
        for ancestor in root.ancestors() {
            for name in [
                ".cargo/config",
                ".cargo/config.toml",
                "rust-toolchain",
                "rust-toolchain.toml",
            ] {
                this.graph_files.insert(ancestor.join(name));
            }
        }
        if let Some(home) = ctx.cargo_home() {
            let dir = root.join(home);
            this.graph_files
                .extend([dir.join("config"), dir.join("config.toml")]);
        }
        // Bracket cfg evaluation with this input snapshot and the final graph
        // check in Sources::new, including nested Cargo configuration includes.
        let snapshot = this.scan_files(ctx)?;
        this.configuration = Configuration::load(root, ctx, !this.host_targets.is_empty())?;
        this.snapshot = this.scan_modules(snapshot, ctx)?;
        Ok(this)
    }

    fn add_package(&mut self, dir: &Path) {
        self.add_root(dir);
        let manifest = dir.join("Cargo.toml");
        if !self.graph_files.insert(manifest.clone()) || dir.starts_with(&self.workspace) {
            return;
        }
        self.graph_files
            .extend(dir.ancestors().skip(1).map(|p| p.join("Cargo.toml")));
        let owner = read_bytes(&manifest)
            .ok()
            .and_then(|bytes| {
                std::str::from_utf8(&bytes)
                    .ok()?
                    .parse::<toml::Table>()
                    .ok()
            })
            .and_then(|doc| Some(dir.join(doc.get("package")?.get("workspace")?.as_str()?)));
        if let Some(owner) = owner {
            self.graph_files.insert(owner.join("Cargo.toml"));
        }
    }

    fn add_root(&mut self, path: &Path) {
        if let Ok(actual) = dunce::canonicalize(path) {
            if actual != path {
                self.aliases.insert(path.into(), actual.clone());
            }
            self.roots.insert(actual);
        }
    }
}
