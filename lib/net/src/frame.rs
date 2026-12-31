//! Length-prefixed frames on a stream: a `u32` little-endian length, then
//! that many bytes of payload.

use std::io;

use stencil_i18n::tr;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

/// Reads one frame of at most `max` bytes.
///
/// # Errors
/// When the stream fails or ends, or with [`io::ErrorKind::InvalidData`]
/// when the frame is larger than `max` (its payload is not read).
pub async fn read_frame(r: &mut (impl AsyncRead + Unpin), max: usize) -> io::Result<Vec<u8>> {
	read_frame_or_eof(r, max)
		.await?
		.ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "early eof"))
}

/// Reads one frame, or `None` if the stream ends between frames.
///
/// # Errors
/// When the prefix or payload is truncated, the stream fails, or the frame
/// exceeds `max`.
#[tracing::instrument(level = "trace", skip_all, name = "quic_read")]
pub async fn read_frame_or_eof(
	r: &mut (impl AsyncRead + Unpin),
	max: usize,
) -> io::Result<Option<Vec<u8>>> {
	let mut prefix = [0; 4];
	let read = r.read(&mut prefix).await?;
	if read == 0 {
		return Ok(None);
	}
	if read < prefix.len() {
		r.read_exact(&mut prefix[read..]).await?;
	}
	let len = usize::try_from(u32::from_le_bytes(prefix)).unwrap_or(usize::MAX);
	if len > max {
		return Err(io::Error::new(io::ErrorKind::InvalidData, tr!("frame.too_large").into_owned()));
	}
	let mut payload = vec![0; len];
	r.read_exact(&mut payload).await?;
	Ok(Some(payload))
}

/// Writes one frame.
///
/// # Errors
/// When the stream fails, or the payload does not fit a frame ([`prefix`]).
#[tracing::instrument(level = "trace", skip_all, name = "quic_write", fields(bytes = payload.len()))]
pub async fn write_frame(w: &mut (impl AsyncWrite + Unpin), payload: &[u8]) -> io::Result<()> {
	let len = prefix(payload.len())?;
	let mut frame = Vec::with_capacity(payload.len() + 4);
	frame.extend_from_slice(&len);
	frame.extend_from_slice(payload);
	w.write_all(&frame).await
}

/// The length prefix of a frame with `len` bytes of payload.
///
/// # Errors
/// When `len` does not fit a `u32`.
pub fn prefix(len: usize) -> io::Result<[u8; 4]> {
	let len =
		u32::try_from(len).map_err(|_| io::Error::other(tr!("frame.too_large").into_owned()))?;
	Ok(len.to_le_bytes())
}

/// Reads the `u64` (little-endian) a stream starts with, such as the id
/// of what a reply stream carries.
///
/// # Errors
/// When the stream ends first.
pub async fn read_stream_header(r: &mut (impl AsyncRead + Unpin)) -> io::Result<u64> {
	r.read_u64_le().await
}
