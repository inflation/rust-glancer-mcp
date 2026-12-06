use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::ptr::{null, null_mut};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Authorization::*;
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Pipes::*;
use windows_sys::Win32::System::Threading::*;

use crate::host::Host;

// Installed entry points are stable executables. Only the small version
// pointer is replaced on upgrade, so an open MCP process cannot lock it.
pub fn launch_installed() -> Result<Option<i32>> {
    let exe = std::env::current_exe()?;
    let pointer_file = exe.with_file_name("rust-glancer-mcp-launcher-v2.location");
    let location = match std::fs::read_to_string(&pointer_file) {
        Ok(path) => path,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let target = std::fs::read_to_string(location.trim())?;
    let mut cmd = Command::new(target.trim());
    if exe.file_stem().and_then(|s| s.to_str()) == Some("rust-glancer-query") {
        cmd.arg("query");
    }
    cmd.args(std::env::args_os().skip(1));
    // The launcher must let a shared host outlive the CLI or MCP client.
    // The host still puts each language server in its own kill-on-close job.
    Ok(Some(cmd.status()?.code().unwrap_or(1)))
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
const PIPE_BUFFER_SIZE: u32 = 64 * 1024;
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
        // A nonblocking write larger than the entire pipe may never make progress.
        match self
            .0
            .write(&buf[..buf.len().min(PIPE_BUFFER_SIZE as usize)])
        {
            Ok(0) if !buf.is_empty() => Err(ErrorKind::WouldBlock.into()),
            result => result,
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn connect(ctx: &crate::request::Request<'_>) -> Result<ClientStream> {
    let path = name(&identity(ctx)?);
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut started = false;
    loop {
        ctx.check()?;
        match open_pipe(&path) {
            Ok(f) => {
                let stream = ClientStream(f);
                // The idle listener can close the pipe after OpenOptions succeeds.
                match prepare_server(&stream) {
                    Ok(()) => return Ok(stream),
                    Err(err)
                        if matches!(
                            err.raw_os_error().map(|code| code as u32),
                            Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED)
                        ) => {}
                    Err(err) => return Err(err.into()),
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if !started {
                    Command::new(std::env::current_exe()?)
                        .arg("--shared-server")
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .creation_flags(DETACHED_PROCESS)
                        .spawn()
                        .context("start Rust Glancer host")?;
                    started = true
                }
            }
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {}
            Err(e) => return Err(e.into()),
        }
        if Instant::now() >= deadline {
            bail!("timed out connecting to Rust Glancer host")
        }
        ctx.pause(Duration::from_millis(50))?;
    }
}
fn open_pipe(path: &str) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .security_qos_flags(SECURITY_ANONYMOUS | SECURITY_SQOS_PRESENT)
        .open(path)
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
    let path = name(&sid);
    let pipe = wide(&path);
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
    let mut server = create_pipe(&pipe, Some(&sa), FILE_FLAG_FIRST_PIPE_INSTANCE)?;
    host.maintain(move || {
        // Wake ConnectNamedPipe. If another client already took its instance,
        // that connection wakes the listener instead.
        let _ = open_pipe(&path);
    })?;
    while !host.is_stopping() {
        wait_for_pipe_client(&server)?;
        if host.is_stopping() {
            break;
        }
        let next = create_pipe(&pipe, Some(&sa), 0)?;
        host.accept(ClientStream(std::mem::replace(&mut server, next)));
    }
    Ok(())
}
fn create_pipe(
    name: &[u16],
    security: Option<&SECURITY_ATTRIBUTES>,
    flags: u32,
) -> io::Result<File> {
    let handle = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | flags,
            PIPE_TYPE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            PIPE_BUFFER_SIZE,
            PIPE_BUFFER_SIZE,
            0,
            security.map_or(null(), std::ptr::from_ref),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_handle(handle) })
}
fn wait_for_pipe_client(server: &File) -> io::Result<()> {
    if unsafe { ConnectNamedPipe(server.as_raw_handle(), null_mut()) } == 0 {
        let err = io::Error::last_os_error();
        if !matches!(
            err.raw_os_error().map(|code| code as u32),
            Some(ERROR_PIPE_CONNECTED | ERROR_NO_DATA)
        ) {
            return Err(err);
        }
    }
    Ok(())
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
    // The detached host has no console to inherit. Redirecting stdio alone
    // still lets Windows open a terminal for each helper or language server.
    let mut child = cmd
        .creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW)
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

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::ipc::{TimedIo, receive, send};
    use crate::request::Request;

    #[test]
    fn round_trips_frames_larger_than_the_pipe() -> Result<()> {
        let path = format!(r"\\.\pipe\rust-glancer-frame-test-{}", std::process::id());
        let mut server = ClientStream(create_pipe(
            &wide(&path),
            None,
            FILE_FLAG_FIRST_PIPE_INSTANCE,
        )?);
        let mut client = ClientStream(open_pipe(&path)?);
        prepare_server(&server)?;
        prepare_server(&client)?;
        let peer = thread::spawn(move || -> Result<()> {
            let ctx = Request::new(Duration::from_secs(5), || false);
            let mut io = TimedIo {
                stream: &mut server,
                ctx: &ctx,
            };
            let value = receive(&mut io)?;
            send(&mut io, &value)?;
            finish_reply(&server, &ctx)
        });
        let ctx = Request::new(Duration::from_secs(5), || false);
        let mut io = TimedIo {
            stream: &mut client,
            ctx: &ctx,
        };
        let value = serde_json::json!("0123456789".repeat(3 * PIPE_BUFFER_SIZE as usize / 10));
        send(&mut io, &value)?;
        assert_eq!(receive(&mut io)?, value);
        drop(client);
        peer.join().unwrap()
    }

    #[test]
    fn empty_connection_wakes_pipe_listener() -> Result<()> {
        let path = format!(r"\\.\pipe\rust-glancer-idle-test-{}", std::process::id());
        let server = create_pipe(&wide(&path), None, FILE_FLAG_FIRST_PIPE_INSTANCE)?;
        let (finished, result) = mpsc::channel();
        let listener = thread::spawn(move || finished.send(wait_for_pipe_client(&server)));
        drop(open_pipe(&path)?);
        result
            .recv_timeout(Duration::from_secs(5))
            .context("empty connection did not wake the pipe listener")??;
        listener.join().unwrap()?;
        assert_eq!(open_pipe(&path).unwrap_err().kind(), ErrorKind::NotFound);
        Ok(())
    }
}
