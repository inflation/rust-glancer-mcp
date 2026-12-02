//! Target filters for the offline retry of Cargo metadata.
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::files::read_bytes;
use crate::request::Request;

pub fn configured(root: &Path, ctx: &Request<'_>) -> Result<Vec<String>> {
    let mut targets = explicit_targets(&configs(root, ctx)?, ctx);
    if targets.is_empty() {
        targets.push("host-tuple".into());
    }
    Ok(targets)
}

pub fn explicit_targets(configs: &[(PathBuf, toml::Table)], ctx: &Request<'_>) -> Vec<String> {
    if let Some(target) = ctx
        .analysis
        .get("CARGO_BUILD_TARGET")
        .and_then(|s| s.to_str())
    {
        return vec![target.to_owned()];
    }
    let mut targets = Vec::new();
    for (_, config) in configs {
        if let Some(value) = config.get("build").and_then(|v| v.get("target")) {
            if let Some(target) = value.as_str() {
                if targets.is_empty() {
                    targets.push(target.to_owned());
                }
                return targets;
            }
            if let Some(list) = value.as_array() {
                targets.extend(list.iter().filter_map(|v| v.as_str().map(str::to_owned)));
            }
        }
    }
    targets.sort_unstable();
    targets.dedup();
    targets
}

pub fn configs(root: &Path, ctx: &Request<'_>) -> Result<Vec<(PathBuf, toml::Table)>> {
    let mut configs = Vec::new();
    let mut seen = HashSet::new();
    // Inspect higher-priority files first. Cargo prefers the extensionless
    // spelling if both files exist in one directory.
    for directory in root
        .ancestors()
        .map(|p| p.join(".cargo"))
        .chain(ctx.cargo_home().map(|p| root.join(p)))
    {
        let legacy = directory.join("config");
        let mut pending = vec![if legacy.is_file() {
            legacy
        } else {
            directory.join("config.toml")
        }];
        while let Some(path) = pending.pop() {
            ctx.check()?;
            let Some(base) = path.parent().and_then(|p| dunce::canonicalize(p).ok()) else {
                continue;
            };
            let Some(name) = path.file_name() else {
                continue;
            };
            if !seen.insert(base.join(name)) {
                continue;
            }
            let Some(config) = read_bytes(&path)
                .ok()
                .and_then(|b| std::str::from_utf8(&b).ok()?.parse::<toml::Table>().ok())
            else {
                continue;
            };
            // Later includes take precedence over earlier includes.
            if let Some(includes) = config.get("include").and_then(|v| v.as_array()) {
                pending.extend(
                    includes
                        .iter()
                        .filter_map(|item| item.as_str().or_else(|| item.get("path")?.as_str()))
                        .map(|p| base.join(p)),
                );
            }
            configs.push((path, config));
        }
    }
    Ok(configs)
}
