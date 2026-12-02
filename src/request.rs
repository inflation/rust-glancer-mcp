//! One budget for the entire query, including retries and both sides of IPC.
use std::cell::Cell;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};

pub const LIMIT: Duration = Duration::from_secs(90);
const POLL: Duration = Duration::from_millis(25);

// Only settings that select the Rust analysis environment cross the private IPC
// boundary. Registry credentials and unrelated process variables stay local.
pub type AnalysisEnv = std::collections::BTreeMap<String, std::ffi::OsString>;
fn analysis_key(key: &str) -> bool {
    (cfg!(windows) && key == "RUST_GLANCER_PATH")
        || matches!(
            key,
            "CARGO_HOME"
                | "CARGO_TARGET_DIR"
                | "CARGO_NET_OFFLINE"
                | "CARGO_INCREMENTAL"
                | "CARGO_ENCODED_RUSTFLAGS"
                | "RUSTUP_HOME"
                | "RUSTUP_TOOLCHAIN"
                | "RUSTC"
                | "RUSTC_WRAPPER"
                | "RUSTC_WORKSPACE_WRAPPER"
                | "RUSTFLAGS"
                | "RUSTDOCFLAGS"
                | "PATH"
        )
        || [
            "CARGO_BUILD_",
            "CARGO_TARGET_",
            "CARGO_PROFILE_",
            "CARGO_CFG_",
        ]
        .iter()
        .any(|prefix| key.starts_with(prefix))
}

fn local_analysis() -> &'static AnalysisEnv {
    static LOCAL: std::sync::OnceLock<AnalysisEnv> = std::sync::OnceLock::new();
    LOCAL.get_or_init(|| {
        let mut vars: AnalysisEnv = std::env::vars_os()
            .filter_map(|(k, v)| {
                let mut k = k.into_string().ok()?;
                if cfg!(windows) {
                    k.make_ascii_uppercase();
                }
                analysis_key(&k).then_some((k, v))
            })
            .collect();
        #[cfg(windows)]
        {
            let selected = vars
                .get("RUST_GLANCER_PATH")
                .map(std::path::PathBuf::from)
                .or_else(|| {
                    std::env::current_exe()
                        .ok()
                        .map(|p| p.with_file_name("rust-glancer.exe"))
                        .filter(|p| p.is_file())
                })
                .unwrap_or_else(|| "rust-glancer.exe".into());
            let path = if selected.components().count() > 1 {
                std::path::absolute(&selected).unwrap_or(selected)
            } else {
                vars.get("PATH")
                    .and_then(|paths| {
                        std::env::split_paths(paths)
                            .map(|dir| dir.join(&selected))
                            .find(|p| p.is_file())
                    })
                    .unwrap_or(selected)
            };
            vars.insert("RUST_GLANCER_PATH".into(), path.into_os_string());
        }
        if !vars.contains_key("CARGO_HOME")
            && let Some(home) = std::env::home_dir()
        {
            vars.insert("CARGO_HOME".into(), home.join(".cargo").into_os_string());
        }
        vars
    })
}

pub struct Request<'a> {
    pub analysis: std::borrow::Cow<'static, AnalysisEnv>,
    started: Instant,
    deadline: Instant,
    cancelled: Box<dyn Fn() -> bool + 'a>,
    pub cargo: Cell<Duration>,
    pub refresh: Cell<Duration>,
    pub upstream: Cell<Duration>,
    pub retry_wait: Cell<Duration>,
}

impl<'a> Request<'a> {
    pub fn new(timeout: Duration, cancelled: impl Fn() -> bool + 'a) -> Self {
        let started = Instant::now();
        Self {
            analysis: std::borrow::Cow::Borrowed(local_analysis()),
            started,
            deadline: started + timeout.min(LIMIT),
            cancelled: Box::new(cancelled),
            cargo: Cell::default(),
            refresh: Cell::default(),
            upstream: Cell::default(),
            retry_wait: Cell::default(),
        }
    }

    pub fn set_analysis(&mut self, value: &serde_json::Value) -> Result<()> {
        let vars: AnalysisEnv = serde_json::from_value(value.clone())?;
        anyhow::ensure!(
            vars.keys().all(|k| analysis_key(k)),
            "unknown analysis environment setting"
        );
        self.analysis = std::borrow::Cow::Owned(vars);
        Ok(())
    }

    pub fn configure(&self, command: &mut Command) {
        for key in local_analysis().keys() {
            if !self.analysis.contains_key(key) {
                command.env_remove(key);
            }
        }
        command.envs(self.analysis.iter());
    }

    pub fn cargo_home(&self) -> Option<std::path::PathBuf> {
        self.analysis
            .get("CARGO_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::home_dir().map(|p| p.join(".cargo")))
    }

    pub fn output(&self, command: &mut Command) -> Result<Output> {
        self.check()?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (child, mut group) = crate::platform::spawn_engine(command)?;
        let pid = child.id();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(child.wait_with_output());
        });
        match self.receive(&rx) {
            Ok(output) => Ok(output?),
            Err(err) => {
                group.terminate(pid);
                Err(err)
            }
        }
    }

    pub fn expiry_ms(&self) -> u64 {
        (Self::wall_time() + self.deadline.saturating_duration_since(Instant::now())).as_millis()
            as u64
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    pub fn until(deadline: Instant, cancelled: impl Fn() -> bool + 'a) -> Self {
        let mut ctx = Self::new(LIMIT, cancelled);
        ctx.deadline = deadline;
        ctx
    }

    pub fn from_wire(
        transport: &Request<'_>,
        expiry: Option<u64>,
        cancelled: impl Fn() -> bool + 'a,
    ) -> Self {
        let left = expiry
            .map(|ms| Duration::from_millis(ms).saturating_sub(Self::wall_time()))
            .unwrap_or(LIMIT);
        let mut ctx = Self::new(left, cancelled);
        ctx.started = transport.started;
        ctx.deadline = ctx.deadline.min(transport.deadline);
        ctx
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    fn wall_time() -> Duration {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
    }

    pub fn check(&self) -> Result<()> {
        if (self.cancelled)() {
            bail!("request cancelled")
        }
        if Instant::now() >= self.deadline {
            bail!("request deadline exceeded")
        }
        Ok(())
    }

    pub fn pause(&self, duration: Duration) -> Result<()> {
        let end = Instant::now() + duration;
        loop {
            self.check()?;
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            thread::sleep(left.min(POLL));
        }
    }

    pub fn receive_until<T>(&self, rx: &Receiver<T>, until: Instant) -> Result<Option<T>> {
        loop {
            self.check()?;
            let left = until
                .min(self.deadline)
                .saturating_duration_since(Instant::now());
            match rx.recv_timeout(left.min(POLL)) {
                Ok(v) => return Ok(Some(v)),
                Err(RecvTimeoutError::Disconnected) => bail!("worker disconnected"),
                Err(RecvTimeoutError::Timeout) if Instant::now() >= until => return Ok(None),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    pub fn receive<T>(&self, rx: &Receiver<T>) -> Result<T> {
        self.receive_until(rx, self.deadline)?
            .ok_or_else(|| anyhow::anyhow!("request deadline exceeded"))
    }
}

pub fn timed<T>(counter: &Cell<Duration>, f: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let result = f();
    counter.set(counter.get() + start.elapsed());
    result
}
