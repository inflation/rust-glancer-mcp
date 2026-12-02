//! Length-prefixed private host transport and deadline-aware I/O.
use std::io::{self, Read, Write};

use anyhow::{Result, ensure};
use serde_json::Value;

use crate::platform;
use crate::request::Request;
pub const MAX_FRAME: usize = 128 * 1024 * 1024;

// At 64 admitted workers this caps concurrent incoming frame storage at 128 MiB.
pub(crate) const MAX_REQUEST: usize = 2 * 1024 * 1024;
pub(crate) fn receive(stream: &mut impl Read) -> Result<Value> {
    receive_limited(stream, MAX_FRAME)
}
pub(crate) fn receive_limited(stream: &mut impl Read, limit: usize) -> Result<Value> {
    let mut prefix = [0; 4];
    stream.read_exact(&mut prefix)?;
    let size = u32::from_le_bytes(prefix) as usize;
    ensure!(size <= limit, "bridge frame exceeds {limit} bytes");
    let mut body = vec![0; size];
    stream.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}
pub(crate) fn send(stream: &mut impl Write, value: &Value) -> Result<()> {
    let data = serde_json::to_vec(value)?;
    ensure!(data.len() <= MAX_REQUEST, "bridge request exceeds 2 MiB");
    write_frame(stream, &data)
}

pub(crate) fn send_reply(stream: &mut impl Write, value: &Value, limit: usize) -> Result<()> {
    struct Buffer {
        data: Vec<u8>,
        limit: usize,
    }
    impl Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > self.limit - self.data.len() {
                return Err(io::ErrorKind::FileTooLarge.into());
            }
            self.data.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut buffer = Buffer {
        data: Vec::new(),
        limit,
    };
    match serde_json::to_writer(&mut buffer, value) {
        Ok(()) => write_frame(stream, &buffer.data),
        Err(err) if err.io_error_kind() == Some(io::ErrorKind::FileTooLarge) => write_frame(
            stream,
            br#"{"error":"bridge reply exceeds frame size limit"}"#,
        ),
        Err(err) => Err(err.into()),
    }
}

pub(crate) fn write_frame(stream: &mut impl Write, data: &[u8]) -> Result<()> {
    stream.write_all(&u32::try_from(data.len())?.to_le_bytes())?;
    stream.write_all(data)?;
    stream.flush()?;
    Ok(())
}
// Each transfer gets another chance to observe cancellation even if a peer
// stops midway through a frame. Dropping the connection signals the host.
pub(crate) struct TimedIo<'a, S> {
    pub(crate) stream: &'a mut S,
    pub(crate) ctx: &'a Request<'a>,
}
impl<S> TimedIo<'_, S> {
    fn transfer(&mut self, mut io: impl FnMut(&mut S) -> io::Result<usize>) -> io::Result<usize> {
        loop {
            self.ctx.check().map_err(io::Error::other)?;
            match io(self.stream) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    platform::retry_io()
                }
                result => return result,
            }
        }
    }
}
impl<S: Read> Read for TimedIo<'_, S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.transfer(|s| s.read(buf))
    }
}
impl<S: Write> Write for TimedIo<'_, S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.transfer(|s| s.write(buf))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn oversized_request_is_rejected_from_its_prefix() {
        let prefix = (MAX_REQUEST as u32 + 1).to_le_bytes();
        assert!(
            receive_limited(&mut prefix.as_slice(), MAX_REQUEST)
                .unwrap_err()
                .to_string()
                .contains("frame exceeds")
        );
    }
    #[test]
    fn oversized_response_is_a_complete_error_frame() -> Result<()> {
        let mut wire = Vec::new();
        send_reply(&mut wire, &Value::from("response exceeds test budget"), 8)?;
        let reply = receive(&mut wire.as_slice())?;
        assert_eq!(reply["error"], "bridge reply exceeds frame size limit");
        Ok(())
    }
}
