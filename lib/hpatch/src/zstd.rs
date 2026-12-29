use std::io::{self, BufRead, Read};

use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};

/// A concatenated zstd stream, retaining the decoder's allocations between
/// frames.
pub struct Decoder<R: BufRead> {
	source:       R,
	frame:        FrameDecoder,
	active:       bool,
	content_size: Option<u64>,
	decoded:      u64,
}

impl<R: BufRead> Decoder<R> {
	/// Defers frame decoding until the patch consumer reads.
	pub fn new(source: R, max_window_size: u64) -> Self {
		let mut frame = FrameDecoder::new();
		frame.set_max_window_size(max_window_size);
		Self { source, frame, active: false, content_size: None, decoded: 0 }
	}

	fn start_frame(&mut self) -> io::Result<bool> {
		loop {
			if self.source.fill_buf()?.is_empty() {
				return Ok(false);
			}
			let mut prefix = [0; 5];
			self.source.read_exact(&mut prefix[..4])?;
			let magic = u32::from_le_bytes([prefix[0], prefix[1], prefix[2], prefix[3]]);
			if (0x184d_2a50..=0x184d_2a5f).contains(&magic) {
				let mut length = [0; 4];
				self.source.read_exact(&mut length)?;
				let mut remaining = u32::from_le_bytes(length) as u64;
				while remaining != 0 {
					let available = self.source.fill_buf()?;
					if available.is_empty() {
						return Err(io::Error::new(
							io::ErrorKind::UnexpectedEof,
							"truncated zstd skippable frame",
						));
					}
					let count = remaining.min(available.len() as u64) as usize;
					self.source.consume(count);
					remaining -= count as u64;
				}
				continue;
			}
			if magic != 0xfd2f_b528 {
				return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid zstd magic"));
			}
			self.source.read_exact(&mut prefix[4..])?;
			let descriptor = prefix[4];
			if descriptor & 0x08 != 0 {
				return Err(io::Error::new(
					io::ErrorKind::InvalidData,
					"reserved zstd frame descriptor bit is set",
				));
			}
			// content_size() conflates an absent size with a declared zero. Keep
			// the descriptor to distinguish them, then replay this small prefix.
			self
				.frame
				.reset(prefix.as_slice().chain(&mut self.source))
				.map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
			self.content_size = (descriptor & 0xe0 != 0).then(|| self.frame.content_size());
			self.decoded = 0;
			self.active = true;
			return Ok(true);
		}
	}

	fn finish_frame(&mut self) -> io::Result<()> {
		if self.content_size.is_some_and(|size| size != self.decoded) {
			return Err(io::Error::new(io::ErrorKind::InvalidData, "zstd content size mismatch"));
		}
		// ruzstd hashes bytes as they are collected, not as blocks are decoded.
		// Only compare after the finished frame's output is completely drained.
		if let Some(expected) = self.frame.get_checksum_from_data()
			&& self.frame.get_calculated_checksum() != Some(expected)
		{
			return Err(io::Error::new(io::ErrorKind::InvalidData, "zstd checksum mismatch"));
		}
		self.active = false;
		Ok(())
	}
}

impl<R: BufRead> Read for Decoder<R> {
	fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
		if output.is_empty() {
			return Ok(0);
		}
		loop {
			if !self.active && !self.start_frame()? {
				return Ok(0);
			}
			if self.frame.can_collect() == 0 && !self.frame.is_finished() {
				self
					.frame
					.decode_blocks(&mut self.source, BlockDecodingStrategy::UptoBlocks(1))
					.map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
				continue;
			}
			let count = self.frame.read(output)?;
			self.decoded = self.decoded.checked_add(count as u64).ok_or_else(|| {
				io::Error::new(io::ErrorKind::InvalidData, "zstd content size overflow")
			})?;
			if self.content_size.is_some_and(|size| self.decoded > size) {
				return Err(io::Error::new(io::ErrorKind::InvalidData, "zstd content size mismatch"));
			}
			if self.frame.is_finished() && self.frame.can_collect() == 0 {
				self.finish_frame()?;
			}
			if count != 0 {
				return Ok(count);
			}
			// Empty and skippable frames are not the end of a concatenated stream.
		}
	}
}
