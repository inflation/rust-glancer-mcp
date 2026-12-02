use std::fs::{self, DirBuilder, File};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use std::{env, thread};

use anyhow::{Result, bail, ensure};

use crate::host::Host;

// On Linux current_exe() acquires a " (deleted)" suffix after an atomic upgrade.
// Capture the installed path while the persistent MCP client is starting.
static EXECUTABLE: OnceLock<PathBuf> = OnceLock::new();

pub fn remember_executable() -> Result<()> {
    let exe = env::current_exe()?;
    let stable = exe
        .parent()
        .and_then(|release| release.parent())
        .filter(|versions| versions.ends_with("versions"))
        .and_then(|versions| versions.parent())
        .filter(|dir| dir.join("current").is_symlink())
        .map(|dir| dir.join("current/rust-glancer-mcp"));
    let _ = EXECUTABLE.set(stable.unwrap_or(exe));
    Ok(())
}
fn identity(meta: &fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

fn directory(id: (u64, u64), exe: &std::path::Path) -> Result<PathBuf> {
    // A short fallback also fits Darwin's sockaddr_un when TMPDIR is long.
    let uid = unsafe { libc::geteuid() };
    let mut name = format!("codex-rust-glancer-{:x}-{:x}", id.0, id.1);
    if let Some(engine) = env::var_os("RUST_GLANCER_PATH") {
        let path = PathBuf::from(engine);
        let mut hash = DefaultHasher::new();
        if path.components().count() > 1 {
            std::path::absolute(path)?.hash(&mut hash);
        } else {
            path.hash(&mut hash);
            env::var_os("PATH").hash(&mut hash);
        }
        name.push_str(&format!("-{:x}", hash.finish()));
    } else {
        let mut hash = DefaultHasher::new();
        exe.with_file_name("rust-glancer").hash(&mut hash);
        name.push_str(&format!("-{:x}", hash.finish()));
    }
    let runtime = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let dir = runtime
        .as_ref()
        .map(|p| p.join(&name))
        .filter(|p| p.join("host.sock").as_os_str().len() < 103)
        .unwrap_or_else(|| {
            // Preserve runtime isolation even when its absolute socket name
            // exceeds the platform's sockaddr_un limit.
            let mut hash = DefaultHasher::new();
            (runtime, name).hash(&mut hash);
            PathBuf::from(format!("/tmp/codex-rust-glancer-{uid}-{:x}", hash.finish()))
        });
    if let Err(e) = DirBuilder::new().mode(0o700).create(&dir)
        && e.kind() != ErrorKind::AlreadyExists
    {
        return Err(e.into());
    }
    let m = fs::symlink_metadata(&dir)?;
    ensure!(
        m.is_dir() && m.uid() == uid && m.mode() & 0o7777 == 0o700,
        "private user-owned runtime directory required: {}",
        dir.display()
    );
    Ok(dir)
}
pub type ServerStream = UnixStream;
pub fn prepare_server(s: &ServerStream) -> io::Result<()> {
    let tick = Some(Duration::from_millis(25));
    s.set_read_timeout(tick)?;
    s.set_write_timeout(tick)
}
pub fn finish_reply(_: &ServerStream, _: &crate::request::Request<'_>) -> Result<()> {
    Ok(())
}
// The kernel has already waited for the socket timeout.
pub fn retry_io() {}

pub fn cancelled(stream: &ServerStream) -> bool {
    let mut fd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut fd, 1, 0) > 0 && fd.revents != 0 }
}

// A blocking Unix connect can sleep indefinitely when the accept queue fills.
fn connect_once(addr: &std::path::Path) -> io::Result<UnixStream> {
    use socket2::{Domain, SockAddr, Socket, Type};
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    match socket.connect(&SockAddr::unix(addr)?) {
        Ok(()) => {}
        Err(e) if e.raw_os_error() == Some(libc::EINPROGRESS) => {
            let mut fd = libc::pollfd {
                fd: socket.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            match unsafe { libc::poll(&mut fd, 1, 25) } {
                -1 => return Err(io::Error::last_os_error()),
                0 => return Err(ErrorKind::WouldBlock.into()),
                _ => {
                    if let Some(err) = socket.take_error()? {
                        return Err(err);
                    }
                }
            }
        }
        Err(e) => return Err(e),
    }
    socket.set_nonblocking(false)?;
    Ok(socket.into())
}

pub fn connect(ctx: &crate::request::Request<'_>) -> Result<UnixStream> {
    let exe = EXECUTABLE.get().expect("executable initialized at startup");
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut starter: Option<thread::JoinHandle<()>> = None;
    loop {
        ctx.check()?;
        let addr = directory(identity(&fs::metadata(exe)?), exe)?.join("host.sock");
        if Instant::now() >= deadline {
            bail!("timed out connecting to {}", addr.display())
        }
        match connect_once(&addr) {
            Ok(s) => {
                let tick = Some(Duration::from_millis(25));
                s.set_read_timeout(tick)?;
                s.set_write_timeout(tick)?;
                return Ok(s);
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                ctx.pause(Duration::from_millis(25))?;
                continue;
            }
            Err(e) if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound) => {}
            Err(e) => return Err(e.into()),
        }
        if starter.as_ref().is_none_or(thread::JoinHandle::is_finished) {
            let mut cmd = Command::new(exe);
            cmd.arg("--shared-server")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() < 0 {
                        Err(io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                });
            }
            let mut child = cmd.spawn()?;
            starter = Some(thread::spawn(move || {
                let _ = child.wait();
            }));
        }
        ctx.pause(Duration::from_millis(50))?;
    }
}
pub fn listen(host: &Arc<Host>) -> Result<()> {
    let exe = env::current_exe()?;
    let id = identity(&fs::metadata(&exe)?);
    let installed = EXECUTABLE.get().expect("executable initialized at startup");
    let dir = directory(id, installed)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("host.lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(()),
        Err(fs::TryLockError::Error(e)) => return Err(e.into()),
    }
    let addr = dir.join("host.sock");
    if let Err(e) = fs::remove_file(&addr)
        && e.kind() != ErrorKind::NotFound
    {
        return Err(e.into());
    }
    // A signal wakes a blocked poll without a timer or a polling thread.
    let (wake, signal_writer) = UnixStream::pair()?;
    for sig in [libc::SIGINT, libc::SIGTERM] {
        signal_hook::low_level::pipe::register(sig, signal_writer.try_clone()?)?;
    }
    let listener = UnixListener::bind(&addr)?;
    host.maintain(move || {
        let _ = (&signal_writer).write_all(&[1]);
    })?;
    let mut fds = [listener.as_raw_fd(), wake.as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    loop {
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, 30_000) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if fds[1].revents != 0 {
            break;
        }
        if !fs::metadata(installed).is_ok_and(|m| identity(&m) == id) {
            // New clients already use the replacement socket. Let accepted
            // requests finish their bounded work before releasing their engines.
            drop(listener);
            while Arc::strong_count(host) > 1 {
                thread::sleep(Duration::from_millis(25));
            }
            break;
        }
        if fds[0].revents == 0 {
            continue;
        }
        match listener.accept() {
            Ok((s, _)) => host.accept(s),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    host.shutdown();
    fs::remove_file(addr)?;
    Ok(())
}
pub struct ProcessGroup;
pub fn spawn_engine(cmd: &mut Command) -> Result<(Child, ProcessGroup)> {
    Ok((cmd.process_group(0).spawn()?, ProcessGroup))
}
impl ProcessGroup {
    pub fn terminate(&mut self, pid: u32) {
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
}
