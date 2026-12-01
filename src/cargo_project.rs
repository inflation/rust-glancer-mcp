//! Cargo subprocesses use the requesting client's toolchain and deadline.
use crate::request::{Request, timed};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::Command,
};

pub fn cargo(ctx: &Request<'_>, root: &Path, args: &[&str]) -> Result<String> {
    let out = timed(&ctx.cargo, || {
        let mut cmd = Command::new("cargo");
        ctx.configure(&mut cmd);
        ctx.output(cmd.args(args).current_dir(root))
    })
    .with_context(|| format!("running cargo {}", args[0]))?;
    ensure!(
        out.status.success(),
        "cargo {}: {}",
        args[0],
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8(out.stdout)?)
}
pub(crate) fn cache_roots(workspace: &Path, ctx: &Request<'_>) -> Result<[PathBuf; 2]> {
    let home = ctx.cargo_home().context("Cargo home unavailable")?;
    Ok(["registry/src", "git/checkouts"].map(|p| {
        let dir = workspace.join(&home).join(p);
        dunce::canonicalize(&dir).unwrap_or(dir)
    }))
}
pub(crate) fn metadata(ctx: &Request<'_>, root: &Path, flag: &str) -> Result<Value> {
    let args = ["metadata", "--offline", flag, "--format-version", "1"];
    let output = cargo(ctx, root, &args).or_else(|err| {
        if flag != "--locked" {
            return Err(err);
        }
        ctx.check()?;
        let platforms = crate::cargo_targets::configured(root, ctx)?;
        let mut filtered = args.to_vec();
        for platform in &platforms {
            filtered.extend(["--filter-platform", platform]);
        }
        cargo(ctx, root, &filtered)
    })?;
    Ok(serde_json::from_str(&output)?)
}
