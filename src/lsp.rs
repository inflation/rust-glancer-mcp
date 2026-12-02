use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use std::{env, thread};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use url::Url;

use crate::cargo_project::{cache_roots, metadata};
use crate::files::read_text;
use crate::host::Live;
use crate::request::{Request, timed};
use crate::sources::{Changes, Sources};
use crate::{catalog, platform};

fn file_uri(path: &Path) -> Result<String> {
    Url::from_file_path(path)
        .map(String::from)
        .map_err(|_| anyhow!("invalid file URI: {}", path.display()))
}
pub fn normalize(args: &mut Value, ctx: &Request<'_>) -> Result<()> {
    catalog::validate(args)?;
    let root = dunce::canonicalize(args["workspace"].as_str().context("workspace required")?)?;
    ensure!(
        root.join("Cargo.toml").is_file(),
        "workspace must contain Cargo.toml"
    );
    ensure!(
        !cache_roots(&root, ctx)?.iter().any(|p| root.starts_with(p)),
        "pass the consuming workspace for dependency queries"
    );
    args["workspace"] = serde_json::to_value(crate::workspace::locate(&root, ctx)?)
        .context("workspace path must be valid UTF-8")?;
    if catalog::operation(args)?.args.contains(&"file")
        && let Some(file) = args["file"].as_str().filter(|s| !s.is_empty())
    {
        let candidate = root.join(file);
        args["file"] = serde_json::to_value(
            dunce::canonicalize(&candidate)
                .with_context(|| format!("resolve Rust source {}", candidate.display()))?,
        )
        .context("resolved Rust source path must be valid UTF-8")?
    }
    Ok(())
}
fn read_message(input: &mut impl BufRead) -> Result<Value> {
    const MAX_HEADER_BYTES: u64 = 8192;
    let mut headers = input.by_ref().take(MAX_HEADER_BYTES);
    let mut length = None;
    loop {
        ensure!(
            headers.limit() > 0,
            "LSP headers exceed {MAX_HEADER_BYTES} bytes"
        );
        let mut line = String::new();
        ensure!(headers.read_line(&mut line)? > 0, "LSP closed its output");
        ensure!(line.ends_with('\n'), "incomplete or oversized LSP header");
        if line.trim_end().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("Content-Length")
        {
            length = Some(v.trim().parse::<usize>()?)
        }
    }
    let size = length.context("missing LSP Content-Length")?;
    ensure!(size <= crate::ipc::MAX_FRAME, "LSP frame exceeds limit");
    let mut body = vec![0; size];
    input.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}

#[derive(Debug)]
struct RpcError {
    method: String,
    code: Option<i64>,
    message: String,
}
impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "LSP {} ({}): {}",
            self.method,
            self.code.unwrap_or(0),
            self.message
        )
    }
}
impl std::error::Error for RpcError {}

fn server_reply(msg: &Value, id: &Value) -> Value {
    let mut reply = json!({"jsonrpc":"2.0","id":id});
    match msg["method"].as_str() {
        Some("workspace/applyEdit") => reply["result"] = json!({"applied":false}),
        Some("workspace/configuration") => {
            if let Some(items) = msg["params"]["items"].as_array() {
                reply["result"] = Value::Array(vec![Value::Null; items.len()]);
            } else {
                reply["error"] = json!({"code":-32602,"message":"expected configuration items"});
            }
        }
        Some("window/workDoneProgress/create") => reply["result"] = Value::Null,
        _ => reply["error"] = json!({"code":-32601,"message":"method not found"}),
    }
    reply
}

pub struct Engine {
    child: Child,
    group: platform::ProcessGroup,
    writer: mpsc::SyncSender<Vec<u8>>,
    live: Arc<Live>,
    rx: mpsc::Receiver<Result<Value>>,
    id: u64,
    pub broken: bool,
    caps: Value,
    primed: bool,
    sources: Sources,
    recent: VecDeque<PathBuf>,
    docs: BTreeMap<PathBuf, (u64, String)>,
}
impl Drop for Engine {
    fn drop(&mut self) {
        self.live.stopped();
        self.group.terminate(self.child.id());
        let _ = self.child.wait();
    }
}
impl Engine {
    pub fn exited(&mut self) -> Result<bool> {
        Ok(!self.live.running() || self.child.try_wait()?.is_some())
    }
    pub fn new(root: &Path, ctx: &Request<'_>, live: Arc<Live>) -> Result<Self> {
        let name = if cfg!(windows) {
            "rust-glancer.exe"
        } else {
            "rust-glancer"
        };
        let bundled = env::current_exe()?.with_file_name(name);
        let bin = ctx
            .analysis
            .get("RUST_GLANCER_PATH")
            .cloned()
            .or_else(|| env::var_os("RUST_GLANCER_PATH"))
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                if bundled.is_file() {
                    bundled
                } else {
                    name.into()
                }
            });
        let sources = Sources::new(root, ctx)?;
        // Command resolves a relative executable against current_dir differently
        // across platforms. Keep bare names on PATH and anchor explicit paths
        // to the host working directory before selecting the Cargo workspace.
        let bin = if bin.is_relative() && bin.components().count() > 1 {
            std::path::absolute(bin)?
        } else {
            bin
        };
        let mut cmd = Command::new(bin);
        ctx.configure(&mut cmd);
        cmd.env("RUST_GLANCER_BRIDGE_SINGLE_WORKSPACE", "1")
            .arg("lsp")
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let (mut child, guard) = platform::spawn_engine(&mut cmd)?;
        let mut stdin = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let (tx, rx) = mpsc::channel();
        live.started();
        let reader_state = live.clone();
        let errors = tx.clone();
        let (writer, frames) = mpsc::sync_channel::<Vec<u8>>(2);
        let replies = writer.clone();
        thread::spawn(move || {
            for bytes in frames {
                let sent = write!(stdin, "Content-Length: {}\r\n\r\n", bytes.len())
                    .and_then(|_| stdin.write_all(&bytes))
                    .and_then(|_| stdin.flush());
                if let Err(err) = sent {
                    let _ = errors.send(Err(err.into()));
                    break;
                }
            }
        });
        thread::spawn(move || {
            loop {
                let msg = read_message(&mut output);
                let done = msg.is_err();
                if let Ok(event) = &msg
                    && let Some(method) = event.get("method")
                {
                    if let Some(id) = event.get("id") {
                        // Server requests can arrive with no client request in flight.
                        // Use the same serialized writer as outbound LSP calls.
                        let reply = server_reply(event, id);
                        if replies.send(reply.to_string().into_bytes()).is_err() {
                            reader_state.stopped();
                            let _ = tx.send(Err(anyhow!("LSP input disconnected")));
                            break;
                        }
                        continue;
                    }
                    if method != "experimental/serverStatus" {
                        continue;
                    }
                    reader_state.report(&event["params"]);
                    continue;
                }
                if done {
                    reader_state.stopped();
                }
                if tx.send(msg).is_err() || done {
                    break;
                }
            }
        });
        let mut engine = Self {
            child,
            group: guard,
            writer,
            live,
            rx,
            id: 0,
            broken: false,
            caps: Value::Null,
            primed: false,
            sources,
            docs: BTreeMap::new(),
            recent: VecDeque::new(),
        };
        let uri = file_uri(root)?;
        let params = json!({
            "processId":std::process::id(),
            "rootUri":uri,
            "workspaceFolders":[{"uri":uri,"name":root.file_name().unwrap_or_default().to_string_lossy()}],
            "capabilities":{
                "experimental":{"serverStatusNotification":true},
                "workspace":{"workspaceEdit":{"documentChanges":true}},
                "textDocument":{
                    "codeAction":{
                        "codeActionLiteralSupport":{"codeActionKind":{"valueSet":["quickfix","refactor.rewrite"]}},
                        "isPreferredSupport":true
                    },
                    "completion":{"completionItem":{
                        "labelDetailsSupport":true,
                        "resolveSupport":{"properties":["detail","documentation","additionalTextEdits"]}
                    }}
                }
            },
            "initializationOptions":{"diagnostics":{"onSave":false}}
        });
        let result = timed(&ctx.upstream, || engine.request(ctx, "initialize", params))?;
        ensure!(
            result["capabilities"].is_object(),
            "LSP initialize returned invalid capabilities"
        );
        engine.caps = result["capabilities"].clone();
        engine.notify(ctx, "initialized", json!({}))?;
        Ok(engine)
    }
    fn write(&mut self, ctx: &Request<'_>, v: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&v)?;
        loop {
            ctx.check()?;
            match self.writer.try_send(bytes) {
                Ok(()) => return Ok(()),
                Err(mpsc::TrySendError::Full(data)) => {
                    bytes = data;
                    ctx.pause(Duration::from_millis(1))?;
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    self.broken = true;
                    bail!("LSP input disconnected")
                }
            }
        }
    }
    fn notify(&mut self, ctx: &Request<'_>, method: &str, params: Value) -> Result<()> {
        self.write(
            ctx,
            json!({"jsonrpc":"2.0","method":method,"params":params}),
        )
    }
    fn incoming(&mut self, message: Result<Value>) -> Result<Value> {
        if message.is_err() {
            self.broken = true;
        }
        message
    }
    fn wait_for_index(&self, ctx: &Request<'_>) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(1);
        while self.live.running()
            && self.live.ready_revision().is_none()
            && Instant::now() < deadline
        {
            ctx.pause(Duration::from_millis(25))?;
        }
        Ok(())
    }
    fn request(&mut self, ctx: &Request<'_>, method: &str, params: Value) -> Result<Value> {
        self.id += 1;
        self.write(
            ctx,
            json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params}),
        )?;
        let mut msg = self.incoming(ctx.receive(&self.rx)?)?;
        if msg["id"].as_u64() != Some(self.id) {
            self.broken = true;
            bail!(
                "invalid LSP response ID for {method}: expected {}, received {}",
                self.id,
                msg["id"]
            );
        }
        if msg.get("result").is_some() == msg.get("error").is_some() {
            self.broken = true;
            bail!("invalid LSP response to {method}: expected exactly one of result or error");
        }
        if msg["jsonrpc"] != "2.0" {
            self.broken = true;
            bail!("invalid LSP response to {method}: expected JSON-RPC 2.0");
        }
        if let Some(err) = msg.get("error") {
            let (Some(detail), Some(code)) = (err["message"].as_str(), err["code"].as_i64()) else {
                self.broken = true;
                bail!("invalid LSP error response to {method}");
            };
            self.broken = detail.contains("engine process exited unexpectedly")
                || (detail.contains("engine RPC") && detail.contains("already shutdown"));
            return Err(RpcError {
                method: method.into(),
                code: Some(code),
                message: detail.into(),
            }
            .into());
        }
        Ok(msg["result"].take())
    }
    fn open(&mut self, ctx: &Request<'_>, path: &Path) -> Result<String> {
        timed(&ctx.refresh, || {
            self.sync_text(
                ctx,
                path,
                read_text(path).with_context(|| format!("read Rust source {}", path.display()))?,
            )
        })
    }
    fn sync_open_close(&self) -> bool {
        let sync = &self.caps["textDocumentSync"];
        sync["openClose"] == true || sync.as_u64().is_some_and(|kind| kind != 0)
    }
    fn sync_text(&mut self, ctx: &Request<'_>, path: &Path, text: String) -> Result<String> {
        let uri = file_uri(path)?;
        let sync = &self.caps["textDocumentSync"];
        let kind = sync
            .as_u64()
            .or_else(|| sync["change"].as_u64())
            .unwrap_or(0);
        self.recent.retain(|p| p != path);
        self.recent.push_back(path.into());
        if self.docs.get(path).is_some_and(|(_, old)| old == &text) {
            return Ok(uri);
        }
        let save = &sync["save"];
        let save_params = if save == true || save.is_object() {
            let mut params = json!({"textDocument":{"uri":uri}});
            if save["includeText"] == true {
                params["text"] = json!(text);
            }
            Some(params)
        } else {
            None
        };
        let version = if let Some((v, old)) = self.docs.get(path) {
            let version = v + 1;
            if kind != 0 {
                let mut edit = json!({"text":text});
                if kind == 2 {
                    let mut line = 0usize;
                    let mut character = 0usize;
                    let mut chars = old.chars().peekable();
                    while let Some(c) = chars.next() {
                        if matches!(c, '\r' | '\n') {
                            if c == '\r' && chars.peek() == Some(&'\n') {
                                chars.next();
                            }
                            line += 1;
                            character = 0;
                        } else {
                            character += c.len_utf16();
                        }
                    }
                    edit["range"] = json!({"start":{"line":0,"character":0},"end":{"line":line,"character":character}});
                }
                self.notify(
                    ctx,
                    "textDocument/didChange",
                    json!({"textDocument":{"uri":uri,"version":version},"contentChanges":[edit]}),
                )?;
            }
            version
        } else {
            if self.sync_open_close() {
                self.notify(
                    ctx,
                    "textDocument/didOpen",
                    json!({"textDocument":{"uri":uri,"languageId":"rust","version":1,"text":text}}),
                )?;
            }
            1
        };
        if let Some(params) = save_params {
            self.notify(ctx, "textDocument/didSave", params)?;
        }
        if self.recent.len() > 64
            && let Some(index) = self
                .recent
                .iter()
                .position(|p| Some(p) != self.sources.workspace_target.as_ref() && p != path)
            && let Some(old) = self.recent.remove(index)
        {
            self.close(ctx, &old)?;
        }
        self.docs.insert(path.into(), (version, text));
        Ok(uri)
    }
    fn refresh(
        &mut self,
        root: &Path,
        ctx: &Request<'_>,
        requested: Option<&Path>,
    ) -> Result<Option<String>> {
        let mut refreshed = None;
        let Changes::Files {
            mut changed,
            removed,
        } = self.sources.changes(ctx)?
        else {
            self.broken = true;
            bail!("Cargo graph changed during query");
        };
        if removed.iter().any(|p| !self.docs.contains_key(p)) {
            self.broken = true;
            bail!("workspace source removed during query");
        }
        for path in removed {
            self.close(ctx, &path)?;
        }
        // Open registry documents live outside the source inventory.
        changed.extend(
            self.docs
                .keys()
                .filter(|p| !self.sources.tracks(p) && Some(p.as_path()) != requested)
                .cloned(),
        );
        for path in changed {
            ctx.check()?;
            // The snapshot tracks link entries to notice retargeting, while LSP
            // documents use the resolved URI already used by direct file queries.
            let path = if path.is_symlink() {
                dunce::canonicalize(&path).unwrap_or(path)
            } else {
                path
            };
            match read_text(&path) {
                Ok(text) => {
                    if !self.primed && !path.starts_with(root) {
                        self.prime(ctx, root)?;
                    }
                    let uri = self.sync_text(ctx, &path, text)?;
                    if Some(path.as_path()) == requested {
                        refreshed = Some(uri);
                    }
                }
                Err(_) if self.docs.contains_key(&path) => {
                    self.close(ctx, &path)?;
                }
                Err(_) => {}
            }
        }
        Ok(refreshed.filter(|_| requested.is_some_and(|p| self.docs.contains_key(p))))
    }
    fn close(&mut self, ctx: &Request<'_>, path: &Path) -> Result<()> {
        if self.sync_open_close() {
            self.notify(
                ctx,
                "textDocument/didClose",
                json!({"textDocument":{"uri":file_uri(path)?}}),
            )?;
        }
        self.recent.retain(|p| p != path);
        self.docs.remove(path);
        Ok(())
    }

    fn open_target(&mut self, ctx: &Request<'_>, path: &Path) -> Result<bool> {
        ctx.check()?;
        if let Ok(path) = dunce::canonicalize(path)
            && (self.sources.is_target(&path) || path.extension().is_some_and(|ext| ext == "rs"))
            && let Ok(text) = read_text(&path)
        {
            self.sync_text(ctx, &path, text)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn prime(&mut self, ctx: &Request<'_>, root: &Path) -> Result<()> {
        if self.primed {
            return Ok(());
        }
        // Source discovery already asked Cargo for this generation's workspace.
        // If the target disappeared or was unreadable, ask Cargo for alternatives.
        if let Some(path) = self.sources.workspace_target.clone() {
            if self.sync_open_close()
                && dunce::canonicalize(&path).is_ok_and(|p| !p.starts_with(root))
            {
                // An external document needs an active workspace engine. Opening
                // the real manifest gives upstream an unambiguous workspace route.
                let manifest = root.join("Cargo.toml");
                self.notify(
                    ctx,
                    "textDocument/didOpen",
                    json!({"textDocument":{
                        "uri":file_uri(&manifest)?, "languageId":"toml", "version":1,
                        "text": read_text(&manifest)?
                    }}),
                )?;
            }
            if self.open_target(ctx, &path)? {
                self.primed = true;
                return Ok(());
            }
        }
        let meta = metadata(ctx, root, "--no-deps")?;
        let members = meta["workspace_members"]
            .as_array()
            .context("missing workspace members")?;
        for pkg in meta["packages"].as_array().context("missing packages")? {
            if !members.contains(&pkg["id"]) {
                continue;
            }
            for t in pkg["targets"].as_array().context("missing targets")? {
                let src = t["src_path"].as_str().context("missing src_path")?;
                if self.open_target(ctx, Path::new(src))? {
                    self.primed = true;
                    return Ok(());
                }
            }
        }
        bail!("workspace has no readable local Rust target")
    }
    pub fn inspect(&mut self, root: &Path, a: &Value, ctx: &Request<'_>) -> Result<Value> {
        let op = catalog::operation(a)?;
        let requested = a["file"]
            .as_str()
            .filter(|_| op.args.contains(&"file"))
            .map(Path::new);
        let refreshed = timed(&ctx.refresh, || self.refresh(root, ctx, requested));
        let refreshed = match refreshed {
            Ok(value) => value,
            Err(err) => {
                // changes() has consumed its batch. Rebuild before reusing this generation.
                self.broken = true;
                return Err(err);
            }
        };
        match op.name {
            "operations" => return Ok(catalog::available(&self.caps)),
            "capabilities" => return Ok(self.caps.clone()),
            _ => ensure!(
                op.supported(&self.caps),
                "{} unavailable: missing {}",
                op.name,
                op.provider
            ),
        }
        let uri = if op.args.contains(&"file") {
            let path = dunce::canonicalize(
                a["file"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .context("file required")?,
            )?;
            ensure!(
                path.extension().is_some_and(|e| e == "rs") || self.sources.is_rust_source(&path),
                "file must be Rust source"
            );
            let caches = cache_roots(root, ctx)?;
            let cache = caches
                .iter()
                .find(|dir| path.starts_with(dir))
                .map(PathBuf::as_path);
            ensure!(
                cache.is_some()
                    || self.sources.external_source(&path)
                    || !self.sources.foreign_package(&path),
                "file belongs to an independent Cargo package"
            );
            let external = cache.is_some() || !path.starts_with(root);
            if external {
                ensure!(
                    match cache {
                        Some(cache) => self.sources.owns_cached(&path, cache),
                        None => self.sources.owns_local_source(&path),
                    },
                    "file outside workspace and dependencies"
                );
                timed(&ctx.refresh, || self.prime(ctx, root))?;
            }
            let uri = match refreshed {
                Some(uri) => uri,
                None => self.open(ctx, &path)?,
            };
            if !external {
                self.primed = true;
            }
            Some(uri)
        } else {
            timed(&ctx.refresh, || self.prime(ctx, root))?;
            None
        };
        let params = catalog::params(op, a, uri.as_deref())?;
        let retry_empty = matches!(
            op.name,
            "hover"
                | "references"
                | "definition"
                | "type_definition"
                | "implementation"
                | "document_symbols"
                | "workspace_symbols"
        );
        let mut attempt = 0;
        loop {
            attempt += 1;
            // An empty response computed before readiness may arrive *after* the ready
            // notification. Only trust a miss from one uninterrupted ready interval.
            let ready_revision = self.live.ready_revision();
            match timed(&ctx.upstream, || {
                self.request(ctx, op.method, params.clone())
            }) {
                Ok(v) => {
                    let empty = v.is_null()
                        || v.as_array().is_some_and(Vec::is_empty)
                        || v.as_object().is_some_and(|o| o.is_empty());
                    let stable =
                        ready_revision.is_some() && ready_revision == self.live.ready_revision();
                    if retry_empty && empty && attempt >= 12 && self.live.indexing_busy() {
                        bail!(
                            "incomplete {} result: workspace is still indexing",
                            op.method
                        );
                    }
                    if !retry_empty || !empty || stable || attempt >= 12 {
                        return Ok(crate::host::wrap_result(v));
                    }
                    if !self.live.has_status() {
                        if attempt >= 2 {
                            return Ok(crate::host::wrap_result(v));
                        }
                        timed(&ctx.retry_wait, || ctx.pause(Duration::from_millis(75)))?;
                    } else {
                        timed(&ctx.retry_wait, || self.wait_for_index(ctx))?;
                    }
                    continue;
                }
                Err(e) => {
                    let Some(rpc) = e.downcast_ref::<RpcError>() else {
                        return Err(e);
                    };
                    let msg = &rpc.message;
                    // A cold project can take longer than twelve seconds to
                    // establish its analysis route. Honor the request deadline.
                    let pending_route = rpc.code == Some(-32801)
                        && msg.contains("analysis route is still being resolved");
                    if self.broken
                        || (attempt >= 12 && !pending_route)
                        || !(msg.contains("being resolved") || rpc.code == Some(-32801))
                    {
                        return Err(e);
                    }
                    if msg.contains("could not be associated") {
                        // Upstream snapshots every open Rust document. A sibling
                        // opened before the workspace became active can block a query
                        // even when the requested document already has a route.
                        let paths: Vec<_> = self
                            .docs
                            .keys()
                            .filter(|p| !p.starts_with(root))
                            .cloned()
                            .collect();
                        if !paths.is_empty() {
                            for path in &paths {
                                self.close(ctx, path)?;
                            }
                            timed(&ctx.retry_wait, || ctx.pause(Duration::from_secs(1)))?;
                            for path in paths {
                                self.open(ctx, &path)?;
                            }
                            continue;
                        }
                    }
                }
            }
            timed(&ctx.retry_wait, || ctx.pause(Duration::from_secs(1)))?
        }
    }
}

#[cfg(test)]
mod framing_tests {
    use super::read_message;

    #[test]
    fn limits_the_entire_header_without_consuming_the_next_frame() {
        let frame = b"Content-Length: 2\r\n\r\n{}";
        let bytes = frame.repeat(2);
        let mut stream = bytes.as_slice();
        for _ in 0..2 {
            assert_eq!(read_message(&mut stream).unwrap(), serde_json::json!({}));
        }
        assert!(stream.is_empty());
        for bytes in [vec![b'x'; 16384], b"x: y\r\n".repeat(3000)] {
            let mut stream = bytes.as_slice();
            assert!(read_message(&mut stream).is_err());
            assert_eq!(bytes.len() - stream.len(), 8192);
        }
    }
}
