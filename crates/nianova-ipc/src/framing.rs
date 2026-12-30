//! Length-prefixed postcard framing for Nianova index service IPC.

use std::io::{self, ErrorKind, Read, Write};

use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

/// Magic bytes identifying Nianova index IPC frames (`"NVIX"`).
pub const PROTOCOL_MAGIC: [u8; 4] = *b"NVIX";

/// Current IPC wire protocol version.
pub const PROTOCOL_VERSION: u16 = 6;

/// Hard upper bound on serialized frame payload size (8 MiB).
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Fixed frame header size: 4-byte magic + 2-byte LE version + 4-byte LE payload length.
pub const FRAME_HEADER_BYTES: usize = 4 + 2 + 4;

/// Errors returned while encoding, decoding, or validating IPC frames.
#[derive(Debug, Error)]
pub enum IpcFrameError {
    #[error("ipc io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid ipc protocol magic: {0:?}")]
    InvalidMagic([u8; 4]),
    #[error("unsupported ipc protocol version: expected {expected}, actual {actual}")]
    UnsupportedVersion { expected: u16, actual: u16 },
    #[error("ipc frame too large: {len} bytes (max {max})")]
    FrameTooLarge { len: usize, max: usize },
    #[error("ipc codec error: {0}")]
    Codec(String),
}

/// Serializes `msg` with `postcard`, writes the frame header and payload, and flushes `writer`.
pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, msg: &T) -> Result<(), IpcFrameError> {
    let payload = postcard::to_stdvec(msg).map_err(|err| IpcFrameError::Codec(err.to_string()))?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(IpcFrameError::FrameTooLarge {
            len: payload.len(),
            max: MAX_FRAME_BYTES,
        });
    }

    let len = u32::try_from(payload.len()).map_err(|_| IpcFrameError::FrameTooLarge {
        len: payload.len(),
        max: MAX_FRAME_BYTES,
    })?;

    let mut header = [0u8; FRAME_HEADER_BYTES];
    header[0..4].copy_from_slice(&PROTOCOL_MAGIC);
    header[4..6].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    header[6..10].copy_from_slice(&len.to_le_bytes());

    writer.write_all(&header)?;
    writer.write_all(&payload)?;
    writer.flush()?;
    Ok(())
}

/// Reads and validates a single framed `postcard` message from `reader`.
///
/// The frame magic, version, and length cap are verified before allocating the payload buffer.
pub fn read_frame<R: Read, T: DeserializeOwned>(reader: &mut R) -> Result<T, IpcFrameError> {
    let mut header = [0u8; FRAME_HEADER_BYTES];
    reader.read_exact(&mut header)?;
    read_frame_after_header(reader, header)
}

/// Reads a framed message, returning `Ok(None)` ONLY when an `ErrorKind::TimedOut`
/// occurs at a clean 0-byte frame boundary before any bytes of the next frame are read.
/// A timeout occurring mid-frame (after >= 1 byte) returns `Err(IpcFrameError::Io(TimedOut))`
/// so callers close the stalled/desynchronized stream instead of continuing.
pub fn read_frame_idle_aware<R: Read, T: DeserializeOwned>(
    reader: &mut R,
) -> Result<Option<T>, IpcFrameError> {
    let mut header = [0u8; FRAME_HEADER_BYTES];
    loop {
        match reader.read(&mut header[..1]) {
            Ok(0) => {
                return Err(IpcFrameError::Io(io::Error::from(ErrorKind::UnexpectedEof)));
            }
            Ok(_) => break,
            Err(err) if err.kind() == ErrorKind::TimedOut => return Ok(None),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(IpcFrameError::Io(err)),
        }
    }

    reader.read_exact(&mut header[1..])?;
    read_frame_after_header(reader, header).map(Some)
}

fn read_frame_after_header<R: Read, T: DeserializeOwned>(
    reader: &mut R,
    header: [u8; FRAME_HEADER_BYTES],
) -> Result<T, IpcFrameError> {
    let magic: [u8; 4] = [header[0], header[1], header[2], header[3]];
    if magic != PROTOCOL_MAGIC {
        return Err(IpcFrameError::InvalidMagic(magic));
    }

    let version = u16::from_le_bytes([header[4], header[5]]);
    if version != PROTOCOL_VERSION {
        return Err(IpcFrameError::UnsupportedVersion {
            expected: PROTOCOL_VERSION,
            actual: version,
        });
    }

    let len_u32 = u32::from_le_bytes([header[6], header[7], header[8], header[9]]);
    let len = usize::try_from(len_u32).map_err(|_| IpcFrameError::FrameTooLarge {
        len: usize::MAX,
        max: MAX_FRAME_BYTES,
    })?;
    if len > MAX_FRAME_BYTES {
        return Err(IpcFrameError::FrameTooLarge {
            len,
            max: MAX_FRAME_BYTES,
        });
    }

    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    postcard::from_bytes(&payload).map_err(|err| IpcFrameError::Codec(err.to_string()))
}
