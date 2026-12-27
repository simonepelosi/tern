//! The rsync style binary delta mode of the file transfer protocol.
//!
//! When a file is requested with `tt=rsync` the two sides exchange a block
//! signature of the file the receiver already has and then a delta built from
//! it, instead of the file itself. The wire format is fixed by kitty's
//! `docs/file-transfer-protocol.rst`: a 12 byte signature header, 20 byte
//! signature records (`uint64` index, `uint32` weak hash, `uint64` strong
//! hash) and a delta made of `Block`, `Data`, `Hash` and `BlockRange`
//! operations, all integers little endian.
//!
//! Hashes are the ones the document names: the rsync rolling checksum for the
//! weak hash, XXH3-64 for the strong block hash and XXH3-128 (in its canonical
//! big endian byte order) as the whole file checksum.
//!
//! Everything here streams: a signature is produced block by block, a delta is
//! applied as it arrives, and the differ's sliding window is bounded by a few
//! blocks, so neither side ever holds a whole file in memory.

use std::{
	collections::HashMap,
	fs::File,
	io::{self, Read, Seek, SeekFrom, Write},
};

use stencil_encoding::hex;
use xxhash_rust::xxh3::{Xxh3, xxh3_64};

/// Size of the signature header.
const HEADER_SIZE: usize = 12;
/// Size of one signature record.
const BLOCK_HASH_SIZE: usize = 20;
/// Size of the XXH3-128 file checksum.
const CHECKSUM_SIZE: usize = 16;
/// Block size used when the size of the file to sign is unknown.
const DEFAULT_BLOCK_SIZE: u64 = 6 * 1024;
/// Largest block size accepted in a signature header.
pub(crate) const MAX_BLOCK_SIZE: u32 = 1024 * 1024;
/// Largest signature chunk handed to the protocol layer.
const CHUNK: usize = 4096;
/// How many blocks worth of literal data the differ buffers.
const DATA_SIZE_MULTIPLE: usize = 8;
/// Upper bound on the number of signature blocks a peer may send.
const MAX_SIGNATURE_BLOCKS: usize = 1 << 22;
/// Modulus of the rolling checksum's two halves.
const M: u32 = 1 << 16;

/// The block size to use when signing a file of the given size.
///
/// This is kitty's choice: the square root of the file size, or a 6 KiB
/// default when the file is empty, clamped to what a peer will accept.
pub(crate) fn block_size_for_file_size(size: u64) -> u32 {
	let bs = if size == 0 {
		DEFAULT_BLOCK_SIZE
	} else {
		(size as f64).sqrt().round() as u64
	};
	bs.clamp(1, u64::from(MAX_BLOCK_SIZE)) as u32
}

/// The canonical (big endian) serialization of an XXH3-128 digest.
fn canonical128(value: u128) -> [u8; CHECKSUM_SIZE] {
	let mut out = [0u8; CHECKSUM_SIZE];
	out[..8].copy_from_slice(&((value >> 64) as u64).to_be_bytes());
	out[8..].copy_from_slice(&(value as u64).to_be_bytes());
	out
}

/// Builds the error reported for a malformed signature or delta.
fn invalid(msg: String) -> io::Error {
	io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// The rsync rolling checksum, as described by the rsync technical report.
#[derive(Clone, Copy, Default)]
struct Rolling {
	/// Sum of the bytes in the window, modulo `M`.
	alpha: u32,
	/// Position weighted sum of the bytes in the window, modulo `M`.
	beta:  u32,
	/// `alpha + M * beta`, the value compared against a signature.
	val:   u32,
	/// Length of the window.
	len:   u32,
	/// First byte of the current window, needed by the next roll.
	first: u8,
}

impl Rolling {
	/// Computes the checksum of a fresh window.
	fn full(&mut self, data: &[u8]) -> u32 {
		if data.is_empty() {
			*self = Self::default();
			return 0;
		}
		let len = data.len() as u32;
		let (mut alpha, mut beta) = (0u32, 0u32);
		for (i, &byte) in data.iter().enumerate() {
			let byte = u32::from(byte);
			alpha = alpha.wrapping_add(byte);
			beta = beta.wrapping_add(len.wrapping_sub(i as u32).wrapping_mul(byte));
		}
		self.len = len;
		self.first = data[0];
		self.alpha = alpha % M;
		self.beta = beta % M;
		self.val = self.alpha + M * self.beta;
		self.val
	}

	/// Slides the window one byte: `first` is the first byte of the new
	/// window, `last` the byte that just entered it.
	fn roll(&mut self, first: u8, last: u8) -> u32 {
		self.alpha = self
			.alpha
			.wrapping_sub(u32::from(self.first))
			.wrapping_add(u32::from(last))
			% M;
		self.beta = self
			.beta
			.wrapping_sub(self.len.wrapping_mul(u32::from(self.first)))
			.wrapping_add(self.alpha)
			% M;
		self.val = self.alpha + M * self.beta;
		self.first = first;
		self.val
	}
}

/// Streams the block signature of an existing file.
pub(crate) struct Signature {
	file:        File,
	block_size:  u32,
	index:       u64,
	header_sent: bool,
	block:       Vec<u8>,
	rolling:     Rolling,
	done:        bool,
}

impl Signature {
	/// Prepares to sign `file`, choosing the block size from its size.
	pub(crate) fn new(file: File, expected_size: u64) -> Self {
		let block_size = block_size_for_file_size(expected_size);
		Self {
			file,
			block_size,
			index: 0,
			header_sent: false,
			block: vec![0; block_size as usize],
			rolling: Rolling::default(),
			done: false,
		}
	}

	/// Appends the next chunk of signature bytes to `out`.
	///
	/// A chunk is at most [`CHUNK`] bytes and always ends on a record
	/// boundary; the header is always the first bytes of the first chunk.
	/// Returns `false` once the file has been read to the end and no new bytes
	/// were produced.
	pub(crate) fn next_chunk(&mut self, out: &mut Vec<u8>) -> io::Result<bool> {
		out.clear();
		if self.done {
			return Ok(false);
		}
		if !self.header_sent {
			out.extend_from_slice(&0u16.to_le_bytes());
			out.extend_from_slice(&0u16.to_le_bytes());
			out.extend_from_slice(&0u16.to_le_bytes());
			out.extend_from_slice(&0u16.to_le_bytes());
			out.extend_from_slice(&self.block_size.to_le_bytes());
			self.header_sent = true;
		}
		while out.len() + BLOCK_HASH_SIZE <= CHUNK {
			let n = read_up_to(&mut self.file, &mut self.block)?;
			if n == 0 {
				self.done = true;
				break;
			}
			let block = &self.block[..n];
			out.extend_from_slice(&self.index.to_le_bytes());
			out.extend_from_slice(&self.rolling.full(block).to_le_bytes());
			out.extend_from_slice(&xxh3_64(block).to_le_bytes());
			self.index += 1;
		}
		Ok(!out.is_empty())
	}
}

/// Where the patcher is in the delta stream.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
	/// Expecting an operation type byte.
	Op,
	/// Collecting the fixed size body of an operation.
	Body,
	/// Streaming the payload of a `Data` operation.
	Data,
	/// Collecting the checksum of a `Hash` operation.
	Hash,
}

/// Applies a serialized delta to an existing file, producing a new one.
///
/// Blocks are copied from `src`, literal data is written through, and the
/// final `Hash` operation is checked against an XXH3-128 of everything written.
pub(crate) struct Patcher {
	src:               File,
	out:               File,
	block_size:        usize,
	src_blocks:        u64,
	block:             Vec<u8>,
	checksum:          Xxh3,
	checksum_verified: bool,
	phase:             Phase,
	op_type:           u8,
	body:              [u8; 12],
	body_len:          usize,
	body_have:         usize,
	data_remaining:    u64,
	hash_len:          usize,
	hash_have:         usize,
	hash:              [u8; CHECKSUM_SIZE],
	total_data:        u64,
}

impl Patcher {
	/// Prepares to write the patched file to `out`, reading old blocks from
	/// `src` with the given block size.
	pub(crate) fn new(src: File, out: File, block_size: u32) -> Self {
		let block_size = block_size as usize;
		let src_len = src.metadata().map_or_default(|m| m.len());
		Self {
			src,
			out,
			block_size,
			src_blocks: src_len.div_ceil(block_size.max(1) as u64),
			block: vec![0; block_size],
			checksum: Xxh3::new(),
			checksum_verified: false,
			phase: Phase::Op,
			op_type: 0,
			body: [0; 12],
			body_len: 0,
			body_have: 0,
			data_remaining: 0,
			hash_len: 0,
			hash_have: 0,
			hash: [0; CHECKSUM_SIZE],
			total_data: 0,
		}
	}

	/// Number of bytes taken from literal data by the delta so far.
	pub(crate) const fn total_data(&self) -> u64 {
		self.total_data
	}

	/// Consumes the next piece of the delta stream.
	pub(crate) fn update(&mut self, delta: &[u8]) -> io::Result<()> {
		let mut rest = delta;
		while !rest.is_empty() {
			let taken = match self.phase {
				Phase::Op => self.start_op(rest)?,
				Phase::Body => self.take_body(rest)?,
				Phase::Data => self.take_data(rest)?,
				Phase::Hash => self.take_hash(rest)?,
			};
			rest = &rest[taken..];
		}
		Ok(())
	}

	/// Checks that the delta ended cleanly and that the checksum verified.
	pub(crate) fn finish(&mut self) -> io::Result<()> {
		if self.phase != Phase::Op {
			return Err(invalid(
				stencil_i18n::tr!("transfer_rsync.there_are_leftover_bytes_in_the_delta").into_owned(),
			));
		}
		if !self.checksum_verified {
			return Err(invalid(
				stencil_i18n::tr!(
					"transfer_rsync.the_checksum_was_not_received_at_the_end_of_the_delta_data"
				)
				.into_owned(),
			));
		}
		self.out.flush()
	}

	/// Reads the type byte that starts an operation.
	fn start_op(&mut self, rest: &[u8]) -> io::Result<usize> {
		self.op_type = rest[0];
		self.body_len = match self.op_type {
			0 => 8,  // Block
			1 => 4,  // Data
			2 => 2,  // Hash
			3 => 12, // BlockRange
			other => {
				return Err(invalid(stencil_i18n::tr!(
					"transfer_rsync.unknown_operation_type",
					other = other
				)));
			},
		};
		self.body_have = 0;
		self.phase = Phase::Body;
		Ok(1)
	}

	/// Collects an operation's fixed size body, applying it once complete.
	fn take_body(&mut self, rest: &[u8]) -> io::Result<usize> {
		let take = (self.body_len - self.body_have).min(rest.len());
		self.body[self.body_have..self.body_have + take].copy_from_slice(&rest[..take]);
		self.body_have += take;
		if self.body_have < self.body_len {
			return Ok(take);
		}
		self.handle_body()?;
		Ok(take)
	}

	/// Streams the payload of a `Data` operation.
	fn take_data(&mut self, rest: &[u8]) -> io::Result<usize> {
		let take = (self.data_remaining as usize).min(rest.len());
		self.write_out(&rest[..take])?;
		self.total_data += take as u64;
		self.data_remaining -= take as u64;
		if self.data_remaining == 0 {
			self.phase = Phase::Op;
		}
		Ok(take)
	}

	/// Collects the checksum of a `Hash` operation and verifies it.
	fn take_hash(&mut self, rest: &[u8]) -> io::Result<usize> {
		let take = (self.hash_len - self.hash_have).min(rest.len());
		self.hash[self.hash_have..self.hash_have + take].copy_from_slice(&rest[..take]);
		self.hash_have += take;
		if self.hash_have == self.hash_len {
			let actual = canonical128(self.checksum.digest128());
			if actual != self.hash {
				return Err(invalid(stencil_i18n::tr!(
					"transfer_rsync.failed_to_verify_overall_file_checksum_actual_expected",
					hex_encode_actual = hex::encode(&actual),
					hex_encode_self_hash = hex::encode(&self.hash)
				)));
			}
			self.checksum_verified = true;
			self.phase = Phase::Op;
		}
		Ok(take)
	}

	/// Dispatches a completed operation body.
	fn handle_body(&mut self) -> io::Result<()> {
		match self.op_type {
			0 => {
				let index = u64::from_le_bytes(self.body[..8].try_into().unwrap());
				self.write_block(index)?;
				self.phase = Phase::Op;
			},
			3 => {
				let index = u64::from_le_bytes(self.body[..8].try_into().unwrap());
				let count = u64::from(u32::from_le_bytes(self.body[8..12].try_into().unwrap()));
				if index
					.checked_add(count)
					.is_none_or(|last| last >= self.src_blocks)
				{
					return Err(invalid(stencil_i18n::tr!(
						"transfer_rsync.block_range_is_outside_the_file_being_patched",
						index = index,
						index_saturating_add_count = index.saturating_add(count)
					)));
				}
				for i in index..=index + count {
					self.write_block(i)?;
				}
				self.phase = Phase::Op;
			},
			1 => {
				self.data_remaining = u64::from(u32::from_le_bytes(self.body[..4].try_into().unwrap()));
				self.phase = if self.data_remaining == 0 {
					Phase::Op
				} else {
					Phase::Data
				};
			},
			_ => {
				let len = usize::from(u16::from_le_bytes(self.body[..2].try_into().unwrap()));
				if len != CHECKSUM_SIZE {
					return Err(invalid(
						stencil_i18n::tr!("transfer_rsync.checksum_digest_not_the_correct_size")
							.into_owned(),
					));
				}
				self.hash_len = len;
				self.hash_have = 0;
				self.phase = Phase::Hash;
			},
		}
		Ok(())
	}

	/// Copies one block of the old file to the output.
	fn write_block(&mut self, index: u64) -> io::Result<()> {
		if index >= self.src_blocks {
			return Err(invalid(stencil_i18n::tr!(
				"transfer_rsync.block_index_is_outside_the_file_being_patched",
				index = index
			)));
		}
		self
			.src
			.seek(SeekFrom::Start(index * self.block_size as u64))?;
		let n = read_up_to(&mut self.src, &mut self.block)?;
		self.checksum.update(&self.block[..n]);
		self.out.write_all(&self.block[..n])
	}

	/// Writes bytes to the output and into the running checksum.
	fn write_out(&mut self, bytes: &[u8]) -> io::Result<()> {
		self.checksum.update(bytes);
		self.out.write_all(bytes)
	}
}

/// Consumes a peer's signature and turns a local file into a delta.
///
/// This is the sending half of the algorithm: the peer sends hashes of the
/// blocks it already has, and the delta contains the blocks that match those
/// hashes plus the literals that changed.
pub(crate) struct Differ {
	block_size:    usize,
	header_ok:     bool,
	pending:       Vec<u8>,
	lookup:        HashMap<u32, Vec<(u64, u64)>>,
	num_blocks:    u64,
	src:           File,
	buf:           Vec<u8>,
	buf_len:       usize,
	eof:           bool,
	pos:           usize,
	window:        usize,
	data_pos:      usize,
	data_sz:       usize,
	rolling:       Rolling,
	hasher:        Xxh3,
	checksum:      Xxh3,
	pending_block: Option<(u64, u64)>,
	finished:      bool,
}

impl Differ {
	/// Prepares to diff `src` against a signature that has not arrived yet.
	pub(crate) fn new(src: File) -> Self {
		Self {
			block_size: 0,
			header_ok: false,
			pending: Vec::new(),
			lookup: HashMap::new(),
			num_blocks: 0,
			src,
			buf: Vec::new(),
			buf_len: 0,
			eof: false,
			pos: 0,
			window: 0,
			data_pos: 0,
			data_sz: 0,
			rolling: Rolling::default(),
			hasher: Xxh3::new(),
			checksum: Xxh3::new(),
			pending_block: None,
			finished: false,
		}
	}

	/// Adds a piece of the peer's serialized signature.
	pub(crate) fn add_signature_data(&mut self, data: &[u8]) -> io::Result<()> {
		self.pending.extend_from_slice(data);
		if !self.header_ok {
			if self.pending.len() < HEADER_SIZE {
				return Ok(());
			}
			self.read_header()?;
		}
		self.read_blocks()
	}

	/// Checks that the signature ended cleanly.
	pub(crate) fn finish_signature_data(&mut self) -> io::Result<()> {
		if !self.pending.is_empty() {
			return Err(invalid(stencil_i18n::tr!(
				"transfer_rsync.there_were_leftover_bytes_in_the_signature_data",
				pending_len = self.pending.len()
			)));
		}
		if !self.header_ok {
			return Err(invalid(
				stencil_i18n::tr!("transfer_rsync.no_header_was_found_in_the_signature_data")
					.into_owned(),
			));
		}
		self.buf = vec![0; self.block_size * (DATA_SIZE_MULTIPLE + 1) + 1];
		Ok(())
	}

	/// Produces the next piece of the serialized delta in `out`.
	///
	/// Returns `true` while there is more of the delta to produce, and `false`
	/// once the final `Hash` operation has been emitted.
	pub(crate) fn next_op(&mut self, out: &mut Vec<u8>) -> io::Result<bool> {
		out.clear();
		if self.finished {
			return Ok(false);
		}
		loop {
			if self.window == 0 {
				if !self.ensure(self.pos + self.block_size, out)? {
					return Ok(self.finish_up(out));
				}
				self.window = self.block_size;
				self
					.rolling
					.full(&self.buf[self.pos..self.pos + self.window]);
			} else {
				if !self.ensure(self.pos + self.window + 1, out)? {
					return Ok(self.finish_up(out));
				}
				self.pos += 1;
				self.data_sz += 1;
				self
					.rolling
					.roll(self.buf[self.pos], self.buf[self.pos + self.window - 1]);
			}
			if !out.is_empty() {
				return Ok(true);
			}
			if let Some(index) = self.matched_block() {
				// Anything scanned since the last match has to be written out
				// before the block that was found.
				self.flush_literals(out);
				self.push_match(index, out);
				self.pos += self.window;
				self.data_pos = self.pos;
				self.data_sz = 0;
				self.window = 0;
				return Ok(true);
			}
		}
	}

	/// Looks for a signature block matching the window at `pos`.
	fn matched_block(&mut self) -> Option<u64> {
		let candidates = self.lookup.get(&self.rolling.val)?;
		let window = &self.buf[self.pos..self.pos + self.window];
		self.hasher.reset();
		self.hasher.update(window);
		let strong = self.hasher.digest();
		candidates
			.iter()
			.find(|(_, hash)| *hash == strong)
			.map(|(index, _)| *index)
	}

	/// Records a matched block, merging it into the pending block range.
	fn push_match(&mut self, index: u64, out: &mut Vec<u8>) {
		match self.pending_block {
			Some((start, end)) if end.checked_add(1) == Some(index) => {
				self.pending_block = Some((start, index));
			},
			Some(range) => {
				emit_blocks(out, range);
				self.pending_block = Some((index, index));
			},
			None => self.pending_block = Some((index, index)),
		}
	}

	/// Emits the pending block range, if any.
	fn flush_pending(&mut self, out: &mut Vec<u8>) {
		if let Some(range) = self.pending_block.take() {
			emit_blocks(out, range);
		}
	}

	/// Emits the buffered literal bytes as a `Data` operation.
	fn flush_literals(&mut self, out: &mut Vec<u8>) {
		if self.data_sz == 0 {
			return;
		}
		self.flush_pending(out);
		let run = &self.buf[self.data_pos..self.data_pos + self.data_sz];
		emit_data(out, run);
		self.data_pos += self.data_sz;
		self.data_sz = 0;
	}

	/// Ends the delta: pending blocks, the tail of the file, then the checksum.
	fn finish_up(&mut self, out: &mut Vec<u8>) -> bool {
		self.flush_literals(out);
		self.flush_pending(out);
		if self.buf_len > self.pos {
			emit_data(out, &self.buf[self.pos..self.buf_len]);
		}
		out.push(2);
		out.extend_from_slice(&(CHECKSUM_SIZE as u16).to_le_bytes());
		out.extend_from_slice(&canonical128(self.checksum.digest128()));
		self.finished = true;
		true
	}

	/// Makes sure the buffer holds `need` bytes, reading more from the file.
	///
	/// Returns `false` at end of file. When the buffer has to make room the
	/// pending operations and literals are flushed into `out` first, which is
	/// why this can produce delta bytes as a side effect.
	fn ensure(&mut self, need: usize, out: &mut Vec<u8>) -> io::Result<bool> {
		// Compacting shifts every position down, so the request moves with it.
		let mut need = need;
		while self.buf_len < need {
			if self.eof {
				return Ok(false);
			}
			if self.buf_len == self.buf.len() {
				// Everything before the window has already been emitted as
				// literals, so it can be dropped to make room. Flushing first
				// keeps the invariant that `data_pos` is the window start.
				self.flush_literals(out);
				let drop = self.data_pos;
				if drop == 0 {
					return Err(invalid(
						stencil_i18n::tr!("transfer_rsync.internal_error_no_room_in_the_differ_buffer")
							.into_owned(),
					));
				}
				self.buf.copy_within(drop..self.buf_len, 0);
				self.buf_len -= drop;
				self.pos -= drop;
				self.data_pos = 0;
				need -= drop;
			}
			let start = self.buf_len;
			let n = self.src.read(&mut self.buf[start..])?;
			if n == 0 {
				self.eof = true;
				return Ok(self.buf_len >= need);
			}
			self.checksum.update(&self.buf[start..start + n]);
			self.buf_len += n;
		}
		Ok(true)
	}

	/// Parses the 12 byte signature header.
	fn read_header(&mut self) -> io::Result<()> {
		let &header = self.pending.first_chunk::<HEADER_SIZE>().unwrap();
		if u16::from_le_bytes(header[0..2].try_into().unwrap()) != 0 {
			return Err(invalid(
				stencil_i18n::tr!("transfer_rsync.invalid_version_in_signature_header").into_owned(),
			));
		}
		if u16::from_le_bytes(header[2..4].try_into().unwrap()) != 0 {
			return Err(invalid(
				stencil_i18n::tr!("transfer_rsync.invalid_checksum_type_in_signature_header")
					.into_owned(),
			));
		}
		if u16::from_le_bytes(header[4..6].try_into().unwrap()) != 0 {
			return Err(invalid(
				stencil_i18n::tr!("transfer_rsync.invalid_strong_hash_in_signature_header")
					.into_owned(),
			));
		}
		if u16::from_le_bytes(header[6..8].try_into().unwrap()) != 0 {
			return Err(invalid(
				stencil_i18n::tr!("transfer_rsync.invalid_weak_hash_in_signature_header").into_owned(),
			));
		}
		let block_size = u32::from_le_bytes(header[8..12].try_into().unwrap());
		if block_size == 0 {
			return Err(invalid(
				stencil_i18n::tr!("transfer_rsync.rsync_signature_header_has_zero_block_size")
					.into_owned(),
			));
		}
		if block_size > MAX_BLOCK_SIZE {
			return Err(invalid(stencil_i18n::tr!(
				"transfer_rsync.rsync_signature_header_has_too_large_block_size",
				block_size = block_size,
				max_block_size = MAX_BLOCK_SIZE
			)));
		}
		self.pending.drain(..HEADER_SIZE);
		self.block_size = block_size as usize;
		self.header_ok = true;
		Ok(())
	}

	/// Consumes every complete signature record in `pending`.
	fn read_blocks(&mut self) -> io::Result<()> {
		let (records, _) = self.pending.as_chunks::<BLOCK_HASH_SIZE>();
		let mut used = 0;
		let mut result = Ok(());
		for record in records {
			let index = u64::from_le_bytes(record[0..8].try_into().unwrap());
			let weak = u32::from_le_bytes(record[8..12].try_into().unwrap());
			let strong = u64::from_le_bytes(record[12..20].try_into().unwrap());
			self.lookup.entry(weak).or_default().push((index, strong));
			used += BLOCK_HASH_SIZE;
			self.num_blocks += 1;
			if self.num_blocks as usize > MAX_SIGNATURE_BLOCKS {
				result = Err(invalid(
					stencil_i18n::tr!("transfer_rsync.too_many_blocks_in_the_signature_data")
						.into_owned(),
				));
				break;
			}
		}
		// One drain for every record consumed, not one per record.
		self.pending.drain(..used);
		result
	}
}

/// Serializes one or more consecutive blocks.
fn emit_blocks(out: &mut Vec<u8>, (start, end): (u64, u64)) {
	if start == end {
		out.push(0);
		out.extend_from_slice(&start.to_le_bytes());
	} else {
		out.push(3);
		out.extend_from_slice(&start.to_le_bytes());
		out.extend_from_slice(&((end - start) as u32).to_le_bytes());
	}
}

/// Serializes a `Data` operation.
fn emit_data(out: &mut Vec<u8>, data: &[u8]) {
	out.push(1);
	out.extend_from_slice(&(data.len() as u32).to_le_bytes());
	out.extend_from_slice(data);
}

/// Reads into `buf` until it is full or the file ends, returning the count.
fn read_up_to(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
	let mut filled = 0;
	while filled < buf.len() {
		match file.read(&mut buf[filled..]) {
			Ok(0) => break,
			Ok(n) => filled += n,
			Err(err) if err.kind() == io::ErrorKind::Interrupted => (),
			Err(err) => return Err(err),
		}
	}
	Ok(filled)
}

#[cfg(test)]
mod tests {
	use xxhash_rust::xxh3::xxh3_128;

	use super::*;
	use crate::transfer::testutil::TempDir;

	/// kitty's own test vectors for the two hashes it uses.
	#[test]
	fn matches_kitty_hash_vectors() {
		assert_eq!(xxh3_64(b"abcd"), 7_248_448_420_886_124_688);
		assert_eq!(hex::encode(&canonical128(xxh3_128(b"abcd"))), "8d6b60383dfa90c21be79eecd1b1353d");
	}

	#[test]
	fn rolling_checksum_agrees_with_recomputation() {
		let data: Vec<u8> = (0..500u16).map(|i| (i % 256) as u8).collect();
		let window = 17;
		let mut rolling = Rolling::default();
		assert_eq!(rolling.full(&data[..window]), Rolling::default().full(&data[..window]));
		for start in 1..data.len() - window {
			let rolled = rolling.roll(data[start], data[start + window - 1]);
			let mut fresh = Rolling::default();
			assert_eq!(rolled, fresh.full(&data[start..start + window]), "window at {start}");
		}
	}

	#[test]
	fn block_size_follows_the_file_size() {
		assert_eq!(block_size_for_file_size(0), 6144);
		assert_eq!(block_size_for_file_size(1), 1);
		assert_eq!(block_size_for_file_size(100), 10);
		assert_eq!(block_size_for_file_size(1_000_000), 1000);
		assert_eq!(block_size_for_file_size(u64::MAX), MAX_BLOCK_SIZE);
	}

	/// Writes `data` to a fresh file and returns the open handle.
	fn file_with(dir: &TempDir, name: &str, data: &[u8]) -> File {
		let path = dir.join(name);
		std::fs::write(&path, data).unwrap();
		File::open(&path).unwrap()
	}

	/// Produces a signature of `data` with the given block size.
	fn signature_of(data: &[u8], expected_size: u64, dir: &TempDir) -> (Vec<u8>, u32) {
		let mut sig = Signature::new(file_with(dir, "signed", data), expected_size);
		let mut out = Vec::new();
		let mut all = Vec::new();
		while sig.next_chunk(&mut out).unwrap() {
			all.extend_from_slice(&out);
		}
		(all, sig.block_size)
	}

	/// Builds a delta from `src` against a signature of `target`.
	fn delta_for(src: &[u8], target: &[u8], dir: &TempDir) -> (Vec<u8>, u32) {
		let (sig, block_size) = signature_of(target, target.len() as u64, dir);
		let mut differ = Differ::new(file_with(dir, "src", src));
		// Signatures arrive in arbitrary pieces; use an awkward size.
		for piece in sig.chunks(13) {
			differ.add_signature_data(piece).unwrap();
		}
		differ.finish_signature_data().unwrap();
		assert_eq!(differ.block_size, block_size as usize);
		let mut delta = Vec::new();
		let mut chunk = Vec::new();
		while differ.next_op(&mut chunk).unwrap() {
			delta.extend_from_slice(&chunk);
		}
		(delta, block_size)
	}

	/// Applies `delta` to `target`, writing the result to `out`, in pieces.
	fn apply(
		delta: &[u8],
		target: &[u8],
		block_size: u32,
		dir: &TempDir,
		out: &str,
	) -> (Vec<u8>, u64) {
		let out_path = dir.join(out);
		let out_file = File::create(&out_path).unwrap();
		let mut patcher = Patcher::new(file_with(dir, "target", target), out_file, block_size);
		let mut rest = delta;
		while !rest.is_empty() {
			let take = rest.len().min(11);
			let (head, tail) = rest.split_at(take);
			patcher.update(head).unwrap();
			rest = tail;
		}
		patcher.finish().unwrap();
		(std::fs::read(&out_path).unwrap(), patcher.total_data())
	}

	#[test]
	fn signature_uses_the_documented_layout() {
		let dir = TempDir::new("rsync-sig");
		let data = b"0123456789abcdef";
		let (sig, block_size) = signature_of(data, 16, &dir);
		assert_eq!(block_size, 4, "sqrt(16)");
		assert_eq!(&sig[..12], &[0, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0]);
		assert_eq!(sig.len(), 12 + 4 * BLOCK_HASH_SIZE);
		for i in 0..4u64 {
			let record =
				&sig[12 + i as usize * BLOCK_HASH_SIZE..12 + (i as usize + 1) * BLOCK_HASH_SIZE];
			assert_eq!(u64::from_le_bytes(record[..8].try_into().unwrap()), i);
			let mut fresh = Rolling::default();
			assert_eq!(
				u32::from_le_bytes(record[8..12].try_into().unwrap()),
				fresh.full(&data[i as usize * 4..i as usize * 4 + 4])
			);
			assert_eq!(
				u64::from_le_bytes(record[12..].try_into().unwrap()),
				xxh3_64(&data[i as usize * 4..i as usize * 4 + 4])
			);
		}
	}

	#[test]
	fn signature_keeps_a_short_final_block() {
		let dir = TempDir::new("rsync-short");
		let (sig, block_size) = signature_of(b"abcdef", 6, &dir);
		assert_eq!(block_size, 2);
		assert_eq!(sig.len(), 12 + 3 * BLOCK_HASH_SIZE);
		let last = &sig[12 + 2 * BLOCK_HASH_SIZE..];
		assert_eq!(u64::from_le_bytes(last[12..].try_into().unwrap()), xxh3_64(b"ef"));
	}

	#[test]
	fn signature_holds_only_the_header_for_an_empty_file() {
		let dir = TempDir::new("rsync-empty");
		let (sig, block_size) = signature_of(b"", 0, &dir);
		assert_eq!(block_size, 6144);
		assert_eq!(sig.len(), 12);
	}

	#[test]
	fn round_trips_like_kitty_does() {
		let src: Vec<u8> = (0..2048u32).map(|i| (i % 251) as u8).collect();
		let mut changed = src.clone();
		changed[100] = b'!';
		let spliced: Vec<u8> = changed[..1000]
			.iter()
			.chain(changed[1100..].iter())
			.copied()
			.collect();
		for (i, target) in [&changed, &src, &src[16..], &[], &changed[..2000], &spliced]
			.into_iter()
			.enumerate()
		{
			let dir = TempDir::new("rsync-roundtrip");
			let (delta, block_size) = delta_for(&src, target, &dir);
			let tail = &delta[delta.len() - CHECKSUM_SIZE - 3..];
			assert_eq!(tail[0], 2, "case {i}: the delta must end with a Hash operation");
			assert_eq!(u16::from_le_bytes([tail[1], tail[2]]), CHECKSUM_SIZE as u16);
			let (written, _) = apply(&delta, target, block_size, &dir, "patched");
			assert_eq!(written, src, "case {i}: patched output must equal the source");
		}
	}

	#[test]
	fn round_trips_random_sizes() {
		let mut state = 0x2545_f491_4f6c_dd1du64;
		let mut next = move || {
			state ^= state << 13;
			state ^= state >> 7;
			state ^= state << 17;
			state
		};
		for case in 0..12 {
			let size = (next() % 9000) as usize;
			let src: Vec<u8> = (0..size).map(|_| (next() % 256) as u8).collect();
			let mut target = src.clone();
			for _ in 0..4.min(target.len()) {
				let at = (next() as usize) % target.len();
				target[at] = (next() % 256) as u8;
			}
			let dir = TempDir::new("rsync-random");
			let (delta, block_size) = delta_for(&src, &target, &dir);
			let (written, literal) = apply(&delta, &target, block_size, &dir, "patched");
			assert_eq!(written, src, "case {case} size {size}");
			assert!(
				literal <= src.len() as u64,
				"case {case}: a delta must never be worse than a copy"
			);
		}
	}

	#[test]
	fn patch_of_an_unchanged_file_is_the_file() {
		let dir = TempDir::new("rsync-identity");
		let data: Vec<u8> = (0..1000u32).map(|i| (i % 253) as u8).collect();
		let (delta, block_size) = delta_for(&data, &data, &dir);
		let (written, literal) = apply(&delta, &data, block_size, &dir, "patched");
		assert_eq!(written, data);
		assert!(
			literal < u64::from(block_size),
			"an unchanged file only sends its trailing partial block, sent {literal}"
		);
		assert!(
			delta.len() < 64,
			"an unchanged file should produce a tiny delta, got {}",
			delta.len()
		);
	}

	#[test]
	fn rejects_malformed_signatures() {
		let dir = TempDir::new("rsync-bad-sig");
		let cases: [(usize, u8, u32); 4] = [(0, 1, 16), (2, 1, 16), (4, 1, 16), (6, 1, 16)];
		for (offset, value, block_size) in cases {
			let mut differ = Differ::new(file_with(&dir, "src", b"x"));
			let mut header = [0u8; 12];
			header[offset] = value;
			header[8..].copy_from_slice(&block_size.to_le_bytes());
			assert!(
				differ.add_signature_data(&header).is_err(),
				"header field at {offset} must be validated"
			);
		}
		let mut differ = Differ::new(file_with(&dir, "src", b"x"));
		let mut header = [0u8; 12];
		header[8..].copy_from_slice(&(MAX_BLOCK_SIZE + 1).to_le_bytes());
		assert!(
			differ.add_signature_data(&header).is_err(),
			"an oversized block size must be rejected"
		);
		let mut differ = Differ::new(file_with(&dir, "src", b"x"));
		assert!(differ.add_signature_data(&[0u8; 12]).is_err(), "a zero block size must be rejected");
	}

	#[test]
	fn the_last_block_index_is_not_followed_by_the_first() {
		let dir = TempDir::new("rsync-index-wrap");
		let mut differ = Differ::new(file_with(&dir, "src", b"aaaabbbb"));
		let mut sig = vec![0u8; 8];
		sig.extend_from_slice(&4u32.to_le_bytes());
		for (index, block) in [(u64::MAX, b"aaaa"), (0, b"bbbb")] {
			sig.extend_from_slice(&index.to_le_bytes());
			sig.extend_from_slice(&Rolling::default().full(block).to_le_bytes());
			sig.extend_from_slice(&xxh3_64(block).to_le_bytes());
		}
		differ.add_signature_data(&sig).unwrap();
		differ.finish_signature_data().unwrap();
		let mut delta = Vec::new();
		let mut chunk = Vec::new();
		while differ.next_op(&mut chunk).unwrap() {
			delta.extend_from_slice(&chunk);
		}
		// Two single blocks, then the checksum.
		let mut blocks = vec![0u8];
		blocks.extend_from_slice(&u64::MAX.to_le_bytes());
		blocks.push(0);
		blocks.extend_from_slice(&0u64.to_le_bytes());
		assert_eq!(delta[..blocks.len()], blocks);
		assert_eq!(delta.len(), blocks.len() + 3 + CHECKSUM_SIZE);
	}

	#[test]
	fn rejects_leftover_signature_bytes() {
		let dir = TempDir::new("rsync-leftover");
		let mut differ = Differ::new(file_with(&dir, "src", b"x"));
		let mut header = [0u8; 12];
		header[8..].copy_from_slice(&16u32.to_le_bytes());
		differ.add_signature_data(&header).unwrap();
		differ.add_signature_data(&[7u8; 5]).unwrap();
		assert!(differ.finish_signature_data().is_err(), "a partial record must be reported");
		let mut differ = Differ::new(file_with(&dir, "src", b"x"));
		assert!(differ.finish_signature_data().is_err(), "a missing header must be reported");
	}

	#[test]
	fn rejects_bad_deltas() {
		let dir = TempDir::new("rsync-bad-delta");
		let target: Vec<u8> = (0..64u8).collect();
		let cases: [&[u8]; 4] = [
			&[0, 9, 0, 0, 0, 0, 0, 0, 0], // Block outside the file
			&[9],                         // unknown operation
			&[2, 15, 0],                  // wrong checksum length
			&[3, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255], // huge BlockRange
		];
		for (i, delta) in cases.into_iter().enumerate() {
			let out = File::create(dir.join("out")).unwrap();
			let mut patcher = Patcher::new(file_with(&dir, "target", &target), out, 16);
			assert!(patcher.update(delta).is_err(), "case {i} must be rejected");
		}
	}

	#[test]
	fn rejects_a_wrong_or_missing_checksum() {
		let dir = TempDir::new("rsync-checksum");
		let target: Vec<u8> = (0..64u8).collect();
		let mut delta = vec![0u8];
		delta.extend_from_slice(&0u64.to_le_bytes());
		delta.push(2);
		delta.extend_from_slice(&16u16.to_le_bytes());
		delta.extend_from_slice(&[0u8; 16]);
		let out = File::create(dir.join("out")).unwrap();
		let mut patcher = Patcher::new(file_with(&dir, "target", &target), out, 16);
		assert!(patcher.update(&delta).is_err(), "a wrong checksum must be reported");
		let out = File::create(dir.join("out2")).unwrap();
		let mut patcher = Patcher::new(file_with(&dir, "target", &target), out, 16);
		patcher.update(&[0, 0]).unwrap();
		assert!(patcher.finish().is_err(), "a missing checksum must be reported");
		let out = File::create(dir.join("out3")).unwrap();
		let mut patcher = Patcher::new(file_with(&dir, "target", &target), out, 16);
		patcher.update(&[1, 9, 0, 0, 0, b'a']).unwrap();
		assert!(patcher.finish().is_err(), "a truncated Data operation must be reported");
	}

	#[test]
	fn patcher_copies_blocks_ranges_and_literals() {
		let dir = TempDir::new("rsync-ops");
		let target = b"0123456789abcdefghijklmnopqrstuv";
		let out = File::create(dir.join("out")).unwrap();
		let mut patcher = Patcher::new(file_with(&dir, "target", target), out, 8);
		let mut delta = Vec::new();
		emit_blocks(&mut delta, (3, 3)); // "opqrstuv"
		emit_data(&mut delta, b"-literal-");
		emit_blocks(&mut delta, (0, 1)); // bytes 0..16
		let mut checksum = Xxh3::new();
		checksum.update(b"opqrstuv-literal-0123456789abcdef");
		delta.push(2);
		delta.extend_from_slice(&16u16.to_le_bytes());
		delta.extend_from_slice(&canonical128(checksum.digest128()));
		patcher.update(&delta).unwrap();
		patcher.finish().unwrap();
		assert_eq!(std::fs::read(dir.join("out")).unwrap(), b"opqrstuv-literal-0123456789abcdef");
		assert_eq!(patcher.total_data(), 9);
	}
}
