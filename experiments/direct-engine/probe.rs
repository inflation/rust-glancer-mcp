//! Disposable Linux experiment. The production CLI/MCP clients talk to this host.
#[allow(dead_code)]
#[path = "bridge_support/host.rs"]
mod host;
#[allow(dead_code)]
#[path = "bridge_support/ipc.rs"]
mod ipc;
#[allow(dead_code)]
#[path = "bridge_support/request.rs"]
mod request;
#[allow(dead_code)]
#[path = "bridge_support/unix.rs"]
mod platform;

// Use the shipping engine's allocator and purge hooks in the embedded build.
#[allow(dead_code)]
#[path = "../../../rust-glancer/src/memory/mod.rs"]
mod memory;

mod lsp {
    use crate::{host::Live, request::Request};
    use anyhow::{Context, Result, bail, ensure};
    use gen_lsp_types::Position;
    use rg_lsp_engine::{Service, ServiceNotificationsSink};
    use rg_lsp_proto::{
        DocumentRevision, EditorDocumentSnapshot, EditorSnapshot, EngineConfig, EngineService,
        OpenDocumentSession, OpenDocumentsRevision, SaveProposal,
    };
    use serde_json::{Value, json};
    use std::{fs, path::Path, sync::Arc};
    use tarpc::context;
    use tokio::runtime::Runtime;

    // host.rs also contains the client entry point. All clients in this
    // experiment are the installed bridge, including its path normalization.
    pub fn normalize(_: &mut Value, _: &Request<'_>) -> Result<()> {
        bail!("host-only executable")
    }

    pub struct Engine {
        live: Arc<Live>,
        service: Service,
        runtime: Runtime,
        document: Option<EditorDocumentSnapshot>,
        revision: u32,
        pub broken: bool,
    }

    impl Engine {
        pub fn exited(&mut self) -> Result<bool> {
            Ok(false)
        }

        pub fn new(root: &Path, _: &Request<'_>, live: Arc<Live>) -> Result<Self> {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            let service = runtime.block_on(async {
                let (sink, mut events) = ServiceNotificationsSink::channel();
                tokio::spawn(async move { while events.recv().await.is_some() {} });
                let service = Service::spawn(Arc::new(crate::memory::memory_control()), sink);
                let mut config = EngineConfig::default();
                config.diagnostics.on_save = false;
                config.diagnostics.on_startup = false;
                service
                    .clone()
                    .initialize(context::current(), root.to_owned(), config)
                    .await?;
                service.clone().initialized(context::current()).await?;
                Ok::<_, anyhow::Error>(service)
            })?;
            live.started();
            Ok(Self {
                live,
                service,
                runtime,
                document: None,
                revision: 0,
                broken: false,
            })
        }

        fn refresh(&mut self, path: &Path) -> Result<()> {
            let text = fs::read_to_string(path)?;
            if let Some(doc) = &self.document {
                ensure!(doc.path() == path, "experiment supports one open document");
                if doc.text() == text {
                    return Ok(());
                }
            }
            self.revision += 1;
            let version = i32::try_from(self.revision)?;
            let doc = EditorDocumentSnapshot::new(
                path.to_owned(),
                OpenDocumentSession::new(1),
                DocumentRevision::new(self.revision.into()),
                Some(version),
                text.clone(),
            );
            let save = SaveProposal::new(doc.target().clone(), Some(version), text);
            self.runtime.block_on(async {
                self.service
                    .clone()
                    .invalidate_editor_snapshot(
                        context::current(),
                        OpenDocumentsRevision::new(self.revision.into()),
                    )
                    .await?;
                self.service
                    .clone()
                    .did_save(context::current(), save)
                    .await
            })?;
            self.document = Some(doc);
            Ok(())
        }

        pub fn inspect(&mut self, root: &Path, args: &Value, _: &Request<'_>) -> Result<Value> {
            let op = args["operation"].as_str().context("operation required")?;
            if op == "hover" {
                let path =
                    Path::new(args["file"].as_str().context("file required")?).canonicalize()?;
                ensure!(
                    path.starts_with(root),
                    "workspace files only in this experiment"
                );
                self.refresh(&path)?;
            }
            if op == "workspace_symbols"
                && let Some(doc) = &self.document
            {
                // The probe owns one saved document. Refresh it even when the
                // first query after an external edit is workspace-wide.
                let path = doc.path().to_owned();
                self.refresh(&path)?;
            }
            let editor = EditorSnapshot::new(
                OpenDocumentsRevision::new(self.revision.into()),
                self.document.iter().cloned().collect(),
            );
            let service = self.service.clone();
            let result = match op {
                "hover" => {
                    let target = self
                        .document
                        .as_ref()
                        .context("document required")?
                        .target();
                    let pos = |key: &str| -> Result<u32> {
                        Ok(u32::try_from(
                            args[key]
                                .as_u64()
                                .unwrap_or(1)
                                .checked_sub(1)
                                .context("positions start at one")?,
                        )?)
                    };
                    let input = editor
                        .select(target)
                        .context("document revision mismatch")?
                        .with_position(Position::new(pos("line")?, pos("column")?));
                    json!(
                        self.runtime
                            .block_on(service.hover(context::current(), input))?
                            .into_value()
                    )
                }
                "workspace_symbols" => {
                    let query = args["query"].as_str().unwrap_or_default().to_owned();
                    json!(
                        self.runtime
                            .block_on(service.workspace_symbol(context::current(), editor, query))?
                            .into_value()
                    )
                }
                _ => bail!("experiment supports hover and workspace_symbols"),
            };
            Ok(json!({"result":result}))
        }
    }
    impl Drop for Engine {
        fn drop(&mut self) {
            self.live.stopped();
            let _ = self
                .runtime
                .block_on(self.service.clone().shutdown(context::current()));
        }
    }
}
fn main() -> anyhow::Result<()> {
    platform::remember_executable()?;
    host::run()
}
