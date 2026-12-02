mod cargo_project;
mod cargo_targets;
mod catalog;
mod files;
mod host;
mod ipc;
mod lsp;
#[cfg(unix)]
#[path = "unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "windows.rs"]
mod platform;
mod request;
mod sources;
mod watch;
mod workspace;
use std::env;

use anyhow::{Context, Result, bail};
use serde_json::json;
mod mcp;
fn help() {
    println!(
        "rust-glancer-mcp [mcp | query WORKSPACE OPERATION [--argument VALUE ...]]\nPositions are one-based UTF-16. Use operations for live support.\n"
    );
    for o in catalog::OPERATIONS {
        println!("{:<23} {}", o.name, o.args.join(" "))
    }
}
fn run() -> Result<()> {
    let lease = env::current_exe()?.with_file_name(".lease");
    let _release = if lease
        .parent()
        .and_then(std::path::Path::parent)
        .is_some_and(|dir| dir.ends_with("versions"))
        && lease.is_file()
    {
        let file = std::fs::File::open(lease)?;
        file.lock_shared()?;
        Some(file)
    } else {
        None
    };
    #[cfg(unix)]
    platform::remember_executable()?;
    #[cfg(windows)]
    if let Some(code) = platform::launch_installed()? {
        std::process::exit(code);
    }
    let arguments = env::args_os()
        .skip(1)
        .map(|arg| {
            arg.into_string()
                .map_err(|arg| anyhow::anyhow!("argument is not valid UTF-8: {arg:?}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut args = arguments.into_iter().peekable();
    if args.peek().is_some_and(|mode| mode == "--shared-server") {
        return host::run();
    }
    let invoked = env::args_os().next().unwrap_or_default();
    let mode = match std::path::Path::new(&invoked)
        .file_stem()
        .and_then(|s| s.to_str())
    {
        Some("rust-glancer-query") => "query".into(),
        _ => args.next().unwrap_or_else(|| "mcp".into()),
    };
    match mode.as_str() {
        "mcp" => mcp::run(),
        "--help" | "-h" => {
            help();
            Ok(())
        }
        "query" => {
            let workspace = args
                .next()
                .context("expected WORKSPACE OPERATION; see --help")?;
            if workspace == "--help" || workspace == "-h" {
                help();
                return Ok(());
            }
            let mut a = json!({"workspace":workspace,"operation":args.next().context("operation required")?});
            let schema = catalog::schema();
            while let Some(flag) = args.next() {
                let key = flag
                    .strip_prefix("--")
                    .context("expected --argument")?
                    .replace('-', "_");
                let v = args
                    .next()
                    .with_context(|| format!("value required for {flag}"))?;
                a[&key] = match schema["properties"][&key]["type"].as_str() {
                    Some("integer") => json!(v.parse::<u64>()?),
                    Some("object") => serde_json::from_str(&v)?,
                    Some("string") if key != "operation" && key != "workspace" => json!(v),
                    _ => bail!("unknown option {flag}"),
                };
            }
            println!("{}", serde_json::to_string_pretty(&host::query(a)?)?);
            Ok(())
        }
        _ => bail!("unknown mode {mode}"),
    }
}
fn main() {
    if let Err(e) = run() {
        eprintln!("{e:#}");
        std::process::exit(1)
    }
}
