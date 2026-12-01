use crate::host::Host;
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::{File, OpenOptions},
    io::{self, ErrorKind, Read, Write},
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    process::{Child, Command},
    ptr::{null, null_mut},
    sync::{Arc, OnceLock},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, SECURITY_ATTRIBUTES},
    Storage::FileSystem::*,
    System::{Diagnostics::ToolHelp::*, JobObjects::*, Pipes::*, Threading::*},
};

// Installed entry points are stable executables. Only the small version
// pointer is replaced on upgrade, so an open MCP process cannot lock it.
pub fn launch_installed() -> Result<Option<i32>> {
    let exe = std::env::current_exe()?;
    let pointer_file = exe.with_file_name("rust-glancer-launcher.location");
    let location = match std::fs::read_to_string(&pointer_file) {
        Ok(path) => path,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let target = std::fs::read_to_string(location.trim())?;
    let mut cmd = Command::new(target.trim());
    match exe.file_stem().and_then(|s| s.to_str()) {
        Some("rust-glancer-query") => {
            cmd.arg("query");
        }
        Some("rust-glancer-mcp") => {
            cmd.arg("mcp");
        }
        _ => {}
    }
    cmd.args(std::env::args_os().skip(1));
    let (mut child, _job) = spawn_engine(&mut cmd)?;
    Ok(Some(child.wait()?.code().unwrap_or(1)))
}

fn identity(ctx: &crate::request::Request<'_>) -> Result<String> {
    static SID: OnceLock<String> = OnceLock::new();
    if let Some(sid) = SID.get() {
        return Ok(sid.clone());
    }
    let output = ctx.output(Command::new("whoami.exe").args(["/user", "/fo", "csv", "/nh"]))?;
    ensure!(output.status.success(), "whoami failed");
    let text = String::from_utf8_lossy(&output.stdout);
    let sid = text
        .trim()
        .rsplit(',')
        .next()
        .unwrap_or("")
        .trim_matches('"');
    ensure!(
        sid.starts_with("S-1-") && sid[4..].split('-').all(|n| n.parse::<u64>().is_ok()),
        "invalid user SID"
    );
    Ok(SID.get_or_init(|| sid.to_owned()).clone())
}
fn name(sid: &str) -> String {
    format!(r"\\.\pipe\codex-rust-glancer-shared-v5-{sid}")
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
pub struct ClientStream(File);
pub fn retry_io() {
    thread::sleep(Duration::from_millis(1));
}
impl Read for ClientStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // A broken pipe must remain distinguishable from an empty live pipe.
        let mut available = 0;
        if unsafe {
            PeekNamedPipe(
                self.0.as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                &mut available,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if available == 0 {
            return Err(ErrorKind::WouldBlock.into());
        }
        self.0.read(buf)
    }
}
impl Write for ClientStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.0.write(buf) {
            Ok(0) if !buf.is_empty() => Err(ErrorKind::WouldBlock.into()),
            result => result,
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn connect(ctx: &crate::request::Request<'_>) -> Result<ClientStream> {
    let sid = identity(ctx)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut started = false;
    loop {
        ctx.check()?;
        match OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_ANONYMOUS | SECURITY_SQOS_PRESENT)
            .open(name(&sid))
        {
            Ok(f) => {
                if unsafe {
                    SetNamedPipeHandleState(f.as_raw_handle(), &PIPE_NOWAIT, null_mut(), null_mut())
                } == 0
                {
                    return Err(io::Error::last_os_error().into());
                }
                return Ok(ClientStream(f));
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if !started {
                    let out = ctx.output(Command::new("schtasks.exe").args([
                        "/run",
                        "/tn",
                        &format!("Codex Rust Glancer {sid}"),
                    ]))?;
                    ensure!(
                        out.status.success(),
                        "start scheduled host: {}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                    started = true
                }
            }
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {}
            Err(e) => return Err(e.into()),
        }
        if Instant::now() >= deadline {
            bail!("timed out connecting to Rust Glancer host")
        }
        thread::sleep(Duration::from_millis(50));
    }
}
pub type ServerStream = ClientStream;
pub fn prepare_server(stream: &ServerStream) -> io::Result<()> {
    if unsafe {
        SetNamedPipeHandleState(
            stream.0.as_raw_handle(),
            &PIPE_NOWAIT,
            null_mut(),
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
// Each client closes this one-request connection after reading the reply.
// Waiting for that acknowledgement keeps unread named-pipe data alive.
pub fn finish_reply(stream: &ServerStream, ctx: &crate::request::Request<'_>) -> Result<()> {
    while !cancelled(stream) {
        ctx.pause(Duration::from_millis(1))?;
    }
    Ok(())
}
pub fn cancelled(stream: &ServerStream) -> bool {
    let mut bytes = 0;
    let ok = unsafe {
        PeekNamedPipe(
            stream.0.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &mut bytes,
            null_mut(),
        )
    };
    ok == 0 || bytes != 0
}
struct Descriptor(*mut std::ffi::c_void);
impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}
pub fn listen(host: &Arc<Host>) -> Result<()> {
    let sid = identity(&crate::request::Request::new(crate::request::LIMIT, || {
        false
    }))?;
    let pipe = wide(&name(&sid));
    let mut sd = null_mut();
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide(&format!("D:P(A;;GA;;;{sid})")).as_ptr(),
            1,
            &mut sd,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error().into());
    }
    let sd = Descriptor(sd);
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    let instance = |first| -> Result<File> {
        let handle = unsafe {
            CreateNamedPipeW(
                pipe.as_ptr(),
                PIPE_ACCESS_DUPLEX
                    | if first {
                        FILE_FLAG_FIRST_PIPE_INSTANCE
                    } else {
                        0
                    },
                PIPE_TYPE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                65536,
                65536,
                0,
                &sa,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error().into());
        }
        Ok(unsafe { File::from_raw_handle(handle) })
    };
    let mut server = instance(true)?;
    loop {
        if unsafe { ConnectNamedPipe(server.as_raw_handle(), null_mut()) } == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32)
                && err.raw_os_error() != Some(ERROR_NO_DATA as i32)
            {
                return Err(err.into());
            }
        }
        let next = instance(false)?;
        host.accept(ClientStream(std::mem::replace(&mut server, next)));
    }
}
pub struct ProcessGroup(OwnedHandle);
pub fn spawn_engine(cmd: &mut Command) -> Result<(Child, ProcessGroup)> {
    let raw = unsafe { CreateJobObjectW(null(), null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if unsafe {
        SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            size_of_val(&limits) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    // Keep the primary thread suspended until descendants will inherit the job.
    let mut child = cmd
        .creation_flags(CREATE_SUSPENDED)
        .spawn()
        .context("start suspended child")?;
    if let Err(err) = attach_and_resume(&child, raw) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(err.into());
    }
    Ok((child, ProcessGroup(job)))
}
// Rust 1.89 does not expose the primary thread handle. A freshly created
// suspended process has a single thread, identifiable by its owner PID.
fn attach_and_resume(child: &Child, job: HANDLE) -> io::Result<()> {
    unsafe {
        if AssignProcessToJobObject(job, child.as_raw_handle()) == 0 {
            return Err(io::Error::last_os_error());
        }
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snapshot = OwnedHandle::from_raw_handle(snapshot);
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = size_of_val(&entry) as u32;
        let mut found = Thread32First(snapshot.as_raw_handle(), &mut entry);
        while found != 0 {
            if entry.th32OwnerProcessID == child.id() {
                let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                if thread.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let thread = OwnedHandle::from_raw_handle(thread);
                if ResumeThread(thread.as_raw_handle()) == u32::MAX {
                    return Err(io::Error::last_os_error());
                }
                return Ok(());
            }
            found = Thread32Next(snapshot.as_raw_handle(), &mut entry);
        }
        Err(io::Error::last_os_error())
    }
}
impl ProcessGroup {
    pub fn terminate(&mut self, _: u32) {
        unsafe {
            TerminateJobObject(self.0.as_raw_handle(), 1);
        }
    }
}
