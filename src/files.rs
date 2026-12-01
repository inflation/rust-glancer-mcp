use std::{
    fs,
    io::{self, Read},
    path::Path,
    time::SystemTime,
};

// Source paths can change type during a save. Opening a FIFO must never
// suspend the workspace worker while it waits for a writer.
fn regular_file(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    Ok(file)
}

pub fn read_text(path: &Path) -> io::Result<String> {
    io::read_to_string(regular_file(path)?)
}

pub fn read_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    regular_file(path)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[derive(PartialEq, Eq)]
pub(crate) struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(not(unix))]
    identity: Option<WindowsStamp>,
}

impl Stamp {
    #[cfg(windows)]
    pub(crate) fn has_identity(&self) -> bool {
        self.identity.is_some()
    }
    pub(crate) fn of(_path: &Path, m: &fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            modified: m.modified().ok(),
            len: m.len(),
            #[cfg(unix)]
            identity: (m.dev(), m.ino(), m.ctime(), m.ctime_nsec()),
            #[cfg(not(unix))]
            identity: windows_stamp(_path, m.is_file()),
        }
    }
}

#[cfg(windows)]
#[derive(PartialEq, Eq)]
enum WindowsStamp {
    File(u32, u64, i64),
    Digest([u8; 32]),
}

#[cfg(windows)]
fn windows_stamp(path: &Path, regular_file: bool) -> Option<WindowsStamp> {
    use sha2::{Digest, Sha256};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::*;
    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    let handle = file.as_raw_handle();
    let mut basic = FILE_BASIC_INFO::default();
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // NTFS change time also advances on same-size edits with restored mtimes.
    if unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileBasicInfo,
            std::ptr::from_mut(&mut basic).cast(),
            size_of_val(&basic) as u32,
        )
    } != 0
        && basic.ChangeTime != 0
        && unsafe { GetFileInformationByHandle(handle, &mut info) } != 0
    {
        return Some(WindowsStamp::File(
            info.dwVolumeSerialNumber,
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            basic.ChangeTime,
        ));
    }
    if !regular_file {
        return None;
    }
    let mut file = fs::File::open(path).ok()?;
    let mut hash = Sha256::new();
    let mut chunk = [0; 8192];
    loop {
        let n = io::Read::read(&mut file, &mut chunk).ok()?;
        if n == 0 {
            break;
        }
        hash.update(&chunk[..n]);
    }
    Some(WindowsStamp::Digest(hash.finalize().into()))
}
