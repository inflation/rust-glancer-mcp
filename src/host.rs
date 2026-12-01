use crate::ipc::{MAX_FRAME, TimedIo, receive, send, send_reply, write_frame};
use crate::{
    lsp::{self, Engine},
    platform,
    request::{LIMIT, Request},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, TryLockError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const MAX_WORKERS: usize = 64;

pub fn wrap_result(value: Value) -> Value {
    let mut reply = Value::Object(Default::default());
    reply["result"] = value;
    reply
}

pub fn query(a: Value) -> Result<Value> {
    query_until(a, &Request::new(LIMIT, || false))
}

pub fn query_until(mut args: Value, ctx: &Request<'_>) -> Result<Value> {
    lsp::normalize(&mut args, ctx)?;
    args["_analysis_env"] = serde_json::to_value(ctx.analysis.as_ref())?;
    args["_expires"] = json!(ctx.expiry_ms());
    args["_cargo_us"] = json!(ctx.cargo.get().as_micros() as u64);
    for attempt in 0..2 {
        ctx.check()?;
        let mut socket = platform::connect(ctx)?;
        args["_elapsed_us"] = json!(ctx.elapsed().as_micros() as u64);
        let mut stream = TimedIo {
            stream: &mut socket,
            ctx,
        };
        let reply = send(&mut stream, &args).and_then(|_| receive(&mut stream));
        match reply {
            Ok(mut r) => {
                if let Some(err) = r["error"].as_str() {
                    bail!("{err}")
                }
                return r
                    .get_mut("result")
                    .map(Value::take)
                    .context("invalid host reply");
            }
            Err(e) if attempt == 0 && e.downcast_ref::<std::io::Error>().is_some() => continue,
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

// Each engine generation owns its own state. Late EOF from a replaced engine
// cannot overwrite its successor's status.
#[derive(Default)]
pub struct Live {
    running: AtomicBool,
    indexing: Mutex<(u64, Option<Value>)>,
}
impl Live {
    pub fn running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }
    pub fn started(&self) {
        self.running.store(true, Ordering::Release);
    }
    pub fn stopped(&self) {
        self.running.store(false, Ordering::Release);
    }
    pub fn report(&self, value: &Value) {
        let mut state = self.indexing.lock().unwrap();
        state.0 += 1;
        state.1 = Some(value.clone());
    }
    pub fn has_status(&self) -> bool {
        self.indexing.lock().unwrap().1.is_some()
    }
    pub fn indexing_busy(&self) -> bool {
        self.indexing
            .lock()
            .unwrap()
            .1
            .as_ref()
            .is_some_and(|v| v["quiescent"] == false)
    }
    pub fn ready_revision(&self) -> Option<u64> {
        let state = self.indexing.lock().unwrap();
        state
            .1
            .as_ref()
            .filter(|v| v["health"] == "ok" && v["quiescent"] == true)
            .map(|_| state.0)
    }
}

struct Session {
    engine: Option<Engine>,
    last: Instant,
}
struct Slot {
    session: Mutex<Session>,
    queued: AtomicUsize,
    live: Mutex<Arc<Live>>,
    timings: Mutex<Option<Value>>,
}
impl Default for Slot {
    fn default() -> Self {
        Self {
            session: Mutex::new(Session {
                engine: None,
                last: Instant::now(),
            }),
            queued: AtomicUsize::new(0),
            live: Mutex::default(),
            timings: Mutex::default(),
        }
    }
}
struct Waiting<'a>(&'a AtomicUsize);
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}
#[derive(Default)]
pub struct Host {
    workers: AtomicUsize,
    rejecting: AtomicBool,
    stopping: AtomicBool,
    sessions: Mutex<HashMap<(PathBuf, crate::request::AnalysisEnv), Arc<Slot>>>,
}
impl Host {
    fn status(&self, root: &Path, ctx: &Request<'_>) -> Value {
        let entry = self
            .sessions
            .lock()
            .unwrap()
            .get(&(root.into(), ctx.analysis.as_ref().clone()))
            .cloned();
        let mut status = json!({"workspace":root,"running":false,"indexing":null,"queued":0,"last_request":null});
        if let Some(slot) = entry {
            let live = slot.live.lock().unwrap();
            status["running"] = json!(live.running());
            status["indexing"] = json!(live.indexing.lock().unwrap().1);
            status["queued"] = json!(slot.queued.load(Ordering::Relaxed));
            status["last_request"] = json!(*slot.timings.lock().unwrap());
        }
        status
    }

    fn inspect(&self, args: &Value, ctx: &Request<'_>) -> Result<Value> {
        ctx.check()?;
        let root = Path::new(args["workspace"].as_str().context("workspace required")?);
        ensure!(
            root.join("Cargo.toml").is_file(),
            "workspace must contain Cargo.toml"
        );
        if args["operation"] == "status" {
            return Ok(self.status(root, ctx));
        }
        let slot = self
            .sessions
            .lock()
            .unwrap()
            .entry((root.into(), ctx.analysis.as_ref().clone()))
            .or_default()
            .clone();
        let start = Instant::now();
        slot.queued.fetch_add(1, Ordering::Relaxed);
        let waiting = Waiting(&slot.queued);
        let mut session = loop {
            ctx.check()?;
            match slot.session.try_lock() {
                Ok(guard) => break guard,
                Err(TryLockError::WouldBlock) => ctx.pause(Duration::from_millis(5))?,
                Err(TryLockError::Poisoned(_)) => bail!("workspace session failed"),
            }
        };
        drop(waiting);
        let queue = start.elapsed();
        let result = (|| {
            for attempt in 0..2 {
                ctx.check()?;
                if let Some(engine) = session.engine.as_mut()
                    && engine.exited()?
                {
                    session.engine = None;
                }
                if session.engine.is_none() {
                    let live = Arc::new(Live::default());
                    *slot.live.lock().unwrap() = live.clone();
                    session.engine = Some(Engine::new(root, ctx, live)?);
                }
                let engine = session.engine.as_mut().unwrap();
                let result = engine.inspect(root, args, ctx);
                if let Err(err) = ctx.check() {
                    // A cancelled write or reply may still be in flight. Drop the
                    // entire process group before giving the next query the session.
                    session.engine = None;
                    return Err(err);
                }
                if engine.broken {
                    session.engine = None;
                    if attempt == 0 {
                        continue;
                    }
                }
                return result;
            }
            unreachable!()
        })();
        session.last = Instant::now();
        *slot.timings.lock().unwrap() = Some(
            json!({"operation":args["operation"], "ok":result.is_ok(),
            "queue_us":queue.as_micros() as u64, "cargo_us":ctx.cargo.get().as_micros() as u64,
            "total_us":args["_elapsed_us"].as_u64().unwrap_or(0).saturating_add(ctx.elapsed().as_micros() as u64),
            "retry_wait_us":ctx.retry_wait.get().as_micros() as u64,
            "refresh_us":ctx.refresh.get().as_micros() as u64,"upstream_us":ctx.upstream.get().as_micros() as u64}),
        );
        result
    }

    pub fn accept(self: &Arc<Self>, mut stream: platform::ServerStream) {
        // accept() runs on a single listener; workers release their slots on exit.
        if self.workers.fetch_add(1, Ordering::Relaxed) >= MAX_WORKERS {
            self.workers.fetch_sub(1, Ordering::Relaxed);
            if !self.rejecting.swap(true, Ordering::AcqRel) {
                let host = self.clone();
                if thread::Builder::new()
                    .spawn(move || {
                        if platform::prepare_server(&stream).is_ok() {
                            let budget = Request::new(Duration::from_millis(25), || false);
                            let mut io = TimedIo {
                                stream: &mut stream,
                                ctx: &budget,
                            };
                            if write_frame(
                                &mut io,
                                br#"{"error":"shared host busy; retry request"}"#,
                            )
                            .is_ok()
                            {
                                // Give the peer time to finish writing and read the rejection before close.
                                let _ = std::io::copy(&mut io, &mut std::io::sink());
                            }
                        }
                        host.rejecting.store(false, Ordering::Release);
                    })
                    .is_err()
                {
                    self.rejecting.store(false, Ordering::Release);
                }
            }
            return;
        }
        let host = self.clone();
        let deadline = Instant::now() + LIMIT;
        if thread::Builder::new()
            .spawn(move || {
                let _worker = Waiting(&host.workers);
                let _ = host.serve(stream, deadline);
            })
            .is_err()
        {
            self.workers.fetch_sub(1, Ordering::Relaxed);
        }
    }

    fn serve(&self, mut stream: platform::ServerStream, deadline: Instant) -> Result<()> {
        platform::prepare_server(&stream)?;
        let stopped = || self.stopping.load(Ordering::Acquire);
        let transport = Request::until(deadline, stopped);
        let args = crate::ipc::receive_limited(
            &mut TimedIo {
                stream: &mut stream,
                ctx: &transport,
            },
            crate::ipc::MAX_REQUEST,
        )?;
        let mut ctx = Request::from_wire(&transport, args["_expires"].as_u64(), || {
            stopped() || platform::cancelled(&stream)
        });
        if let Some(vars) = args.get("_analysis_env") {
            ctx.set_analysis(vars)?;
        }
        ctx.cargo.set(Duration::from_micros(
            args["_cargo_us"].as_u64().unwrap_or(0),
        ));
        let end = ctx.deadline();
        let result = self.inspect(&args, &ctx);
        drop(ctx);
        let reply = match result {
            Ok(v) => wrap_result(v),
            Err(err) => json!({"error":format!("{err:#}")}),
        };
        let delivery = Request::until(end, stopped);
        if Instant::now() >= end {
            // A short caller budget may already have expired. Make at most one
            // bounded write of the terminal error, never a retry or a large reply.
            transport.check()?;
            let msg = br#"{"error":"request deadline exceeded"}"#;
            let mut frame = (msg.len() as u32).to_le_bytes().to_vec();
            frame.extend_from_slice(msg);
            let _ = stream.write(&frame);
            return Ok(());
        }
        send_reply(
            &mut TimedIo {
                stream: &mut stream,
                ctx: &delivery,
            },
            &reply,
            MAX_FRAME,
        )?;
        platform::finish_reply(&stream, &delivery)
    }
    fn reap(&self) {
        let candidates: Vec<_> = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, slot)| Arc::strong_count(slot) == 1)
            .map(|(root, slot)| (root.clone(), Arc::clone(slot)))
            .collect();
        for (root, slot) in candidates {
            let missing = root
                .0
                .join("Cargo.toml")
                .try_exists()
                .is_ok_and(|exists| !exists);
            let mut sessions = self.sessions.lock().unwrap();
            if Arc::strong_count(&slot) == 2
                && sessions.get(&root).is_some_and(|s| Arc::ptr_eq(s, &slot))
                && (missing
                    || slot.session.lock().unwrap().last.elapsed() >= Duration::from_secs(1800))
            {
                sessions.remove(&root);
            }
            // The candidate holds the final Arc until after the map lock is released.
        }
    }
    pub fn shutdown(&self) {
        self.stopping.store(true, Ordering::Release);
        let entries = std::mem::take(&mut *self.sessions.lock().unwrap());
        for entry in entries.into_values() {
            entry.session.lock().unwrap().engine.take();
        }
    }
}
pub fn run() -> Result<()> {
    let host = Arc::new(Host::default());
    let h = Arc::downgrade(&host);
    thread::spawn(move || {
        loop {
            thread::sleep(Duration::from_secs(60));
            if let Some(host) = h.upgrade() {
                host.reap()
            } else {
                break;
            }
        }
    });
    let result = platform::listen(&host);
    host.shutdown();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn busy_host_rejects_without_allocating_another_worker() {
        let host = Arc::new(Host::default());
        host.workers.store(MAX_WORKERS, Ordering::Relaxed);
        let (mut client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        let listener = host.clone();
        let thread = thread::spawn(move || listener.accept(server));
        send(&mut client, &json!({"operation":"status"})).unwrap();
        assert!(
            receive(&mut client).unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("busy")
        );
        drop(client);
        thread.join().unwrap();
        assert_eq!(host.workers.load(Ordering::Relaxed), MAX_WORKERS);
    }
    #[cfg(unix)]
    #[test]
    fn paused_transfers_obey_the_absolute_deadline() {
        use std::os::unix::net::UnixStream;
        let host = Host::default();
        let (mut reader, server) = UnixStream::pair().unwrap();
        reader.write_all(&[1]).unwrap();
        let start = Instant::now();
        assert!(
            host.serve(server, start + Duration::from_millis(100))
                .is_err()
        );
        assert!(start.elapsed() < Duration::from_secs(2));

        let (_reader, mut writer) = UnixStream::pair().unwrap();
        platform::prepare_server(&writer).unwrap();
        let ctx = Request::new(Duration::from_millis(100), || false);
        let start = Instant::now();
        let mut io = TimedIo {
            stream: &mut writer,
            ctx: &ctx,
        };
        assert!(io.write_all(&vec![0; 8 * 1024 * 1024]).is_err());
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn queued_request_keeps_idle_session_alive() {
        let host = Host::default();
        let session = Arc::new(Slot::default());
        session.session.lock().unwrap().last = Instant::now() - Duration::from_secs(3600);
        host.sessions.lock().unwrap().insert(
            ("removed-project".into(), Default::default()),
            session.clone(),
        );
        host.reap();
        assert_eq!(host.sessions.lock().unwrap().len(), 1);
        drop(session);
        host.reap();
        assert!(host.sessions.lock().unwrap().is_empty());
    }
}
