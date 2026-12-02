//! Literal Rust source edges. Expansion by procedural macros and build scripts belongs to rustc.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;
use syn::punctuated::Punctuated;
use syn::{Expr, Lit, Meta, Token};

use crate::cargo_targets;
use crate::request::Request;

fn configured_flags(
    root: &Path,
    ctx: &Request<'_>,
    rustc: &std::ffi::OsStr,
    target: &str,
    cfg: &BTreeSet<String>,
    configs: &[(PathBuf, toml::Table)],
) -> Result<Vec<String>> {
    let mut triple = target.to_owned();
    if target == "host-tuple"
        && (configs.iter().any(|(_, c)| c.contains_key("target"))
            || ctx
                .analysis
                .keys()
                .any(|k| k.starts_with("CARGO_TARGET_") && k.ends_with("_RUSTFLAGS")))
    {
        let mut version = Command::new(rustc);
        ctx.configure(&mut version);
        let output = ctx.output(version.current_dir(root).arg("-vV"))?;
        triple = String::from_utf8(output.stdout)?
            .lines()
            .find_map(|l| l.strip_prefix("host: "))
            .unwrap_or("")
            .to_owned();
    }
    // Cargo merges array values and lets higher-priority string values override.
    fn merge(flags: &mut Vec<String>, value: &toml::Value) {
        if let Some(text) = value.as_str() {
            *flags = text.split_whitespace().map(str::to_owned).collect();
        } else if let Some(list) = value.as_array() {
            flags.extend(list.iter().filter_map(|v| v.as_str().map(str::to_owned)));
        }
    }
    let mut by_target = std::collections::BTreeMap::<String, Vec<String>>::new();
    let mut build = Vec::new();
    for (_, config) in configs.iter().rev() {
        if let Some(v) = config.get("build").and_then(|v| v.get("rustflags")) {
            merge(&mut build, v);
        }
        for (key, value) in config
            .get("target")
            .and_then(|v| v.as_table())
            .into_iter()
            .flatten()
        {
            if let Some(v) = value.get("rustflags") {
                merge(by_target.entry(key.clone()).or_default(), v);
            }
        }
    }
    let mut flags = by_target.remove(&triple).unwrap_or_default();
    let key = format!(
        "CARGO_TARGET_{}_RUSTFLAGS",
        triple.to_ascii_uppercase().replace('-', "_")
    );
    if let Some(v) = ctx.analysis.get(&key) {
        flags.extend(v.to_string_lossy().split_whitespace().map(str::to_owned));
    }
    for (key, values) in by_target {
        if key
            .strip_prefix("cfg(")
            .and_then(|s| s.strip_suffix(')'))
            .and_then(|s| syn::parse_str(s).ok())
            .is_some_and(|predicate| matches_cfg(&predicate, cfg, &BTreeSet::new()))
        {
            flags.extend(values);
        }
    }
    if flags.is_empty() {
        flags = build;
        if let Some(v) = ctx.analysis.get("CARGO_BUILD_RUSTFLAGS") {
            flags.extend(v.to_string_lossy().split_whitespace().map(str::to_owned));
        }
    }
    Ok(flags)
}

#[derive(Default)]
pub(super) struct Configuration {
    platforms: Vec<BTreeSet<String>>,
    host: Option<Vec<BTreeSet<String>>>,
}

impl Configuration {
    pub(super) fn load(root: &Path, ctx: &Request<'_>, has_host_targets: bool) -> Result<Self> {
        let configs = cargo_targets::configs(root, ctx)?;
        let compiler = ctx
            .analysis
            .get("RUSTC")
            .or_else(|| ctx.analysis.get("CARGO_BUILD_RUSTC"))
            .map(PathBuf::from)
            .or_else(|| {
                configs.iter().find_map(|(file, config)| {
                    let path = Path::new(config.get("build")?.get("rustc")?.as_str()?);
                    Some(if path.is_relative() && path.components().count() > 1 {
                        file.parent()?.parent()?.join(path)
                    } else {
                        path.to_owned()
                    })
                })
            })
            .unwrap_or_else(|| "rustc".into());
        let compiler = if compiler.is_relative() && compiler.components().count() > 1 {
            root.join(compiler)
        } else {
            compiler
        };
        let mut targets = cargo_targets::explicit_targets(&configs, ctx);
        let explicit_target = !targets.is_empty();
        if !explicit_target {
            targets.push("host-tuple".into());
        }
        let mut result = Self::default();
        // With an explicit Cargo target, host tools do not inherit its rustflags.
        let probes = targets
            .into_iter()
            .map(|target| (target, false))
            .chain((has_host_targets && explicit_target).then(|| ("host-tuple".into(), true)));
        for (target, host) in probes {
            let mut cmd = Command::new(&compiler);
            ctx.configure(&mut cmd);
            cmd.current_dir(root).args(["--print", "cfg"]);
            if target != "host-tuple" {
                cmd.args(["--target", &target]);
            }
            if !host && let Some(flags) = ctx.analysis.get("CARGO_ENCODED_RUSTFLAGS") {
                cmd.args(
                    flags
                        .to_string_lossy()
                        .split('\x1f')
                        .filter(|s| !s.is_empty()),
                );
            } else if !host && let Some(flags) = ctx.analysis.get("RUSTFLAGS") {
                cmd.args(flags.to_string_lossy().split_whitespace());
            }
            let read_cfg = |cmd: &mut Command| -> Result<BTreeSet<String>> {
                let out = ctx.output(cmd)?;
                anyhow::ensure!(
                    out.status.success(),
                    "rustc --print cfg: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                Ok(String::from_utf8(out.stdout)?
                    .lines()
                    .map(str::to_owned)
                    .collect())
            };
            let mut cfg = read_cfg(&mut cmd)?;
            if !host
                && !ctx.analysis.contains_key("RUSTFLAGS")
                && !ctx.analysis.contains_key("CARGO_ENCODED_RUSTFLAGS")
            {
                let flags =
                    configured_flags(root, ctx, cmd.get_program(), &target, &cfg, &configs)?;
                if !flags.is_empty() {
                    cfg = read_cfg(cmd.args(flags))?;
                }
            }
            let platforms = if host {
                result.host.get_or_insert_with(Vec::new)
            } else {
                &mut result.platforms
            };
            platforms.push(cfg.clone());
            cfg.insert("test".into());
            platforms.push(cfg);
        }
        Ok(result)
    }

    pub(super) fn children(
        &self,
        source: &str,
        file: &Path,
        base: &Path,
        host: bool,
        features: &BTreeSet<String>,
    ) -> Option<Vec<(PathBuf, PathBuf)>> {
        let syntax = syn::parse_file(source);
        let expr = if syntax.is_err() {
            syn::parse_str::<Expr>(source).ok()
        } else {
            None
        };
        if syntax.is_err() && expr.is_none() {
            return None;
        }
        let mut paths = BTreeSet::new();
        let platforms = if host {
            self.host.as_ref().unwrap_or(&self.platforms)
        } else {
            &self.platforms
        };
        for platform in platforms {
            let mut visitor = SourceVisitor {
                platform,
                features,
                paths: &mut paths,
                base: base.to_owned(),
                attr_base: file.parent()?.to_owned(),
                file,
            };
            if let Ok(file) = &syntax {
                if visitor.attributes(&file.attrs).is_some() {
                    visitor.visit_file(file);
                }
            } else if let Some(expr) = &expr {
                visitor.visit_expr(expr);
            }
        }
        Some(paths.into_iter().collect())
    }
}

struct SourceVisitor<'a> {
    platform: &'a BTreeSet<String>,
    features: &'a BTreeSet<String>,
    paths: &'a mut BTreeSet<(PathBuf, PathBuf)>,
    base: PathBuf,
    attr_base: PathBuf,
    file: &'a Path,
}

impl SourceVisitor<'_> {
    // Outer None disables the item. Inner None uses Rust's inferred module path.
    fn attributes(&self, attributes: &[syn::Attribute]) -> Option<Option<PathBuf>> {
        let mut pending: Vec<_> = attributes.iter().map(|attr| attr.meta.clone()).collect();
        let mut explicit = None;
        while let Some(attr) = pending.pop() {
            if attr.path().is_ident("path") {
                explicit = string_value(&attr).map(|s| self.attr_base.join(s));
            } else if let Meta::List(list) = attr {
                if list.path.is_ident("cfg")
                    && let Ok(predicate) = list.parse_args()
                    && !matches_cfg(&predicate, self.platform, self.features)
                {
                    return None;
                }
                if list.path.is_ident("cfg_attr")
                    && let Ok(args) =
                        list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                {
                    let mut args = args.into_iter();
                    if args
                        .next()
                        .is_some_and(|p| matches_cfg(&p, self.platform, self.features))
                    {
                        pending.extend(args);
                    }
                }
            }
        }
        Some(explicit)
    }
}

use syn::visit::{self, Visit};
impl<'ast> Visit<'ast> for SourceVisitor<'_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        let attrs = match item {
            syn::Item::Mod(module) => {
                let Some(explicit) = self.attributes(&module.attrs) else {
                    return;
                };
                let ident = module.ident.to_string();
                let name = ident.trim_start_matches("r#");
                let prefix = self.base.join(name);
                if let Some((_, items)) = &module.content {
                    let dir = explicit.unwrap_or(prefix);
                    let mut nested = SourceVisitor {
                        base: dir.clone(),
                        attr_base: dir,
                        paths: self.paths,
                        ..*self
                    };
                    for item in items {
                        nested.visit_item(item);
                    }
                } else if let Some(file) = explicit {
                    if let Some(dir) = file.parent() {
                        self.paths.insert((file.clone(), dir.into()));
                    }
                } else {
                    self.paths
                        .insert((self.base.join(format!("{name}.rs")), prefix.clone()));
                    self.paths.insert((prefix.join("mod.rs"), prefix));
                }
                return;
            }
            syn::Item::Fn(i) => &i.attrs,
            syn::Item::Impl(i) => &i.attrs,
            syn::Item::Macro(i) => &i.attrs,
            syn::Item::Const(i) => &i.attrs,
            syn::Item::Static(i) => &i.attrs,
            syn::Item::Trait(i) => &i.attrs,
            _ => {
                visit::visit_item(self, item);
                return;
            }
        };
        if self.attributes(attrs).is_some() {
            visit::visit_item(self, item);
        }
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if mac.path.is_ident("include")
            && let Ok(name) = mac.parse_body::<syn::LitStr>()
        {
            let file = self.file.with_file_name(name.value());
            if let Some(dir) = file.parent() {
                self.paths.insert((file.clone(), dir.into()));
            }
        }
    }
}

fn string_value(meta: &Meta) -> Option<String> {
    if let Meta::NameValue(pair) = meta
        && let Expr::Lit(value) = &pair.value
        && let Lit::Str(s) = &value.lit
    {
        Some(s.value())
    } else {
        None
    }
}

fn matches_cfg(meta: &Meta, platform: &BTreeSet<String>, features: &BTreeSet<String>) -> bool {
    let Some(name) = meta.path().get_ident().map(ToString::to_string) else {
        return false;
    };
    match meta {
        Meta::Path(_) => platform.contains(&name),
        Meta::NameValue(_) => string_value(meta).is_some_and(|s| {
            if name == "feature" {
                features.contains(&s)
            } else {
                platform.contains(&format!("{name}={s:?}"))
            }
        }),
        Meta::List(list) => {
            let Ok(items) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            else {
                return false;
            };
            let mut values = items.iter().map(|p| matches_cfg(p, platform, features));
            match name.as_str() {
                "all" => values.all(|v| v),
                "any" => values.any(|v| v),
                "not" => items.len() == 1 && !values.next().unwrap(),
                _ => false,
            }
        }
    }
}
