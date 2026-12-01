//! Literal Rust source edges. Expansion by procedural macros and build scripts belongs to rustc.
use crate::{cargo_targets, request::Request};
use anyhow::Result;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::Command,
};
use syn::{Expr, Lit, Meta, Token, punctuated::Punctuated};

#[derive(Default)]
pub(super) struct Configuration {
    platforms: Vec<BTreeSet<String>>,
}

impl Configuration {
    pub(super) fn load(root: &Path, ctx: &Request<'_>) -> Result<Self> {
        let mut platforms = Vec::new();
        for target in cargo_targets::configured(root, ctx)? {
            let mut cmd = Command::new(
                ctx.analysis
                    .get("RUSTC")
                    .map_or(std::ffi::OsStr::new("rustc"), |s| s.as_os_str()),
            );
            ctx.configure(&mut cmd);
            cmd.current_dir(root).args(["--print", "cfg"]);
            if target != "host-tuple" {
                cmd.args(["--target", &target]);
            }
            if let Some(flags) = ctx.analysis.get("CARGO_ENCODED_RUSTFLAGS") {
                cmd.args(
                    flags
                        .to_string_lossy()
                        .split('\x1f')
                        .filter(|s| !s.is_empty()),
                );
            } else if let Some(flags) = ctx.analysis.get("RUSTFLAGS") {
                cmd.args(flags.to_string_lossy().split_whitespace());
            }
            let out = ctx.output(&mut cmd)?;
            anyhow::ensure!(
                out.status.success(),
                "rustc --print cfg: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            platforms.push(
                String::from_utf8(out.stdout)?
                    .lines()
                    .map(str::to_owned)
                    .collect(),
            );
        }
        Ok(Self { platforms })
    }

    pub(super) fn children(
        &self,
        source: &str,
        file: &Path,
        base: &Path,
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
        for platform in &self.platforms {
            let mut visitor = SourceVisitor {
                platform,
                features,
                paths: &mut paths,
                base: base.to_owned(),
                attr_base: file.parent()?.to_owned(),
                file,
            };
            if let Ok(file) = &syntax {
                visitor.visit_file(file);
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
