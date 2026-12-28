//! Pure-Rust RAR4 and RAR5 archive reader with solid/non-solid LZ/Huffman
//! decompression, post-processing filters, RAR5 AES-256-CBC header and file
//! encryption (`PBKDF2-HMAC-SHA256`), and resource [`Limits`].

use std::borrow::Cow;

use aes::{
	Aes256,
	cipher::{Array, BlockCipherDecrypt, KeyInit},
};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use crate::{
	Entry, EntryKind, Error, Limits, Method,
	gzip::crc32,
	normalize_path,
	util::{
		check_entry_count, check_ratio_and_size, check_total_size, ct_eq, decode_latin1,
		dos_datetime_u32, u16_le, u32_le, windows_filetime_to_unix,
	},
};

const RAR4_MARKER: [u8; 7] = [0x52, 0x61, 0x72, 0x21, 0x1a, 0x07, 0x00];
const RAR5_MARKER: [u8; 8] = [0x52, 0x61, 0x72, 0x21, 0x1a, 0x07, 0x01, 0x00];
const MAX_SFX_SCAN: usize = 1024 * 1024;
const MAX_RAR5_HEADER: u64 = 2 * 1024 * 1024;
const MAX_RAR5_KDF_COUNT: u8 = 22;
const MAX_DICT_SIZE: u64 = 1 << 30;

/// Returns whether `bytes` begins with a RAR4 or RAR5 signature at offset 0.
pub fn sniff_at_zero(bytes: &[u8]) -> bool {
	bytes.starts_with(&RAR5_MARKER) || bytes.starts_with(&RAR4_MARKER)
}

/// Scans up to 1 MiB for a RAR4 or RAR5 signature (self-extracting archives).
pub fn sniff_sfx(bytes: &[u8]) -> bool {
	find_marker(bytes).is_some()
}

fn find_marker(bytes: &[u8]) -> Option<(u8, usize)> {
	let limit = bytes.len().min(MAX_SFX_SCAN + RAR5_MARKER.len());
	let window = &bytes[..limit];
	for offset in 0..window.len() {
		if window[offset..].starts_with(&RAR5_MARKER) {
			return Some((5, offset));
		}
		if window[offset..].starts_with(&RAR4_MARKER) {
			return Some((4, offset));
		}
	}
	None
}

#[derive(Clone, Debug)]
struct Rar5FileEnc {
	kdf_count: u8,
	salt:      [u8; 16],
	iv:        [u8; 16],
	psw_check: Option<([u8; 8], [u8; 4])>,
	use_mac:   bool,
}

#[derive(Clone, Debug)]
struct RarRecord {
	format:        u8,
	path:          String,
	kind:          EntryKind,
	data_start:    usize,
	packed_size:   usize,
	unpacked_size: u64,
	method:        u8,
	version:       u8,
	dict_size:     usize,
	solid:         bool,
	crc:           Option<u32>,
	encrypted:     bool,
	rar5_enc:      Option<Rar5FileEnc>,
}

/// Opened RAR4 or RAR5 archive.
pub struct RarArchive<'a> {
	bytes:    &'a [u8],
	records:  Vec<RarRecord>,
	password: Option<String>,
}

impl<'a> RarArchive<'a> {
	/// Opens a RAR4 or RAR5 archive from `bytes`, enforcing `limits` and
	/// optionally decrypting RAR5 encrypted headers with `password`.
	pub(crate) fn open(
		bytes: &'a [u8],
		limits: Limits,
		password: Option<&str>,
	) -> Result<(Self, Vec<Entry>), Error> {
		let (version, marker_off) =
			find_marker(bytes).ok_or_else(|| Error::Malformed("RAR signature not found".into()))?;
		let (records, entries) = if version == 5 {
			parse_rar5(bytes, marker_off, limits, password)?
		} else {
			parse_rar4(bytes, marker_off, limits, password)?
		};
		Ok((Self { bytes, records, password: password.map(str::to_owned) }, entries))
	}

	/// Extracts the entry at `index` under `limits`, decrypting RAR5 files with
	/// `password` (or the password supplied to `open`) when encrypted.
	pub(crate) fn read_entry(
		&self,
		index: usize,
		limits: Limits,
		password: Option<&str>,
	) -> Result<Cow<'a, [u8]>, Error> {
		let target = self
			.records
			.get(index)
			.ok_or_else(|| Error::Malformed("invalid RAR entry index".into()))?;
		if target.kind == EntryKind::Directory {
			return Ok(Cow::Borrowed(&[]));
		}
		if target.encrypted && target.format == 4 {
			return Err(if password.or(self.password.as_deref()).is_none() {
				Error::PasswordRequired
			} else {
				Error::Unsupported("RAR4 file encryption".into())
			});
		}

		// Find start of solid chain (or just this entry when non-solid).
		let mut start = index;
		if target.solid {
			while start > 0
				&& self.records[start].solid
				&& self.records[start - 1].format == target.format
			{
				start -= 1;
			}
		}

		let effective_pw = password.or(self.password.as_deref());
		let mut rar4_dec = Rar4Decoder::new();
		let mut rar5_dec = Rar5Decoder::new();
		let mut chain_total = 0u64;

		for current in start..=index {
			let rec = &self.records[current];
			if rec.kind != EntryKind::File {
				continue;
			}
			check_ratio_and_size(rec.packed_size as u64, rec.unpacked_size, limits, &rec.path)?;
			chain_total = chain_total.saturating_add(rec.unpacked_size);
			check_total_size(chain_total, limits)?;

			let unpacked_usize = usize::try_from(rec.unpacked_size).map_err(|_| {
				Error::TooLarge(stencil_i18n::tr!(
					"error.entry_exceeds_size_limit",
					name = rec.path.as_str()
				))
			})?;
			let packed_raw = self
				.bytes
				.get(rec.data_start..rec.data_start + rec.packed_size)
				.ok_or_else(|| Error::Malformed("truncated RAR member data".into()))?;

			let mut hash_key_for_mac: Option<[u8; 32]> = None;
			let packed: Cow<'a, [u8]> = if let Some(enc) = &rec.rar5_enc {
				let pw = effective_pw.ok_or(Error::PasswordRequired)?;
				let keys = derive_rar5_keys(pw, &enc.salt, enc.kdf_count)?;
				if let Some((stored_check, stored_csum)) = enc.psw_check {
					verify_rar5_psw_check(keys.psw_check, stored_check, stored_csum)?;
				}
				if enc.use_mac {
					hash_key_for_mac = Some(keys.hash_key);
				}
				let decrypted = aes256_cbc_decrypt(&keys.aes_key, &enc.iv, packed_raw)?;
				Cow::Owned(decrypted)
			} else if rec.encrypted {
				return Err(Error::PasswordRequired);
			} else {
				Cow::Borrowed(packed_raw)
			};

			let output: Cow<'a, [u8]> = if rec.method == 0 {
				if rec.rar5_enc.is_some() {
					if packed.len() < unpacked_usize {
						return Err(Error::WrongPassword);
					}
					let slice = packed[..unpacked_usize].to_vec();
					if rec.solid {
						rar5_dec.reset();
					}
					Cow::Owned(slice)
				} else {
					if packed.len() != unpacked_usize {
						return Err(Error::Malformed("RAR stored member size mismatch".into()));
					}
					if rec.solid {
						if rec.format == 4 {
							rar4_dec.reset();
						} else {
							rar5_dec.reset();
						}
					}
					packed
				}
			} else if rec.method <= 5 {
				let decoded = if rec.format == 5 {
					rar5_dec
						.decode(&packed, unpacked_usize, rec.dict_size, rec.solid, rec.version)
						.map_err(|err| map_decrypt_err(err, rec.encrypted))?
				} else {
					rar4_dec.decode(&packed, unpacked_usize, rec.dict_size, rec.solid, rec.version)?
				};
				Cow::Owned(decoded)
			} else {
				return Err(Error::Unsupported(format!("RAR compression method {}", rec.method)));
			};

			if output.len() != unpacked_usize {
				return Err(if rec.encrypted {
					Error::WrongPassword
				} else {
					Error::Malformed(format!("RAR member '{}' size mismatch", rec.path))
				});
			}

			if let Some(expected_crc) = rec.crc {
				let actual_crc = crc32(&output);
				if let Some(hk) = hash_key_for_mac {
					let mac = hmac_sha256(&hk, &actual_crc.to_le_bytes());
					let mut folded = [0u8; 4];
					for (i, &b) in mac.iter().enumerate() {
						folded[i & 3] ^= b;
					}
					if u32::from_le_bytes(folded) != expected_crc {
						return Err(Error::WrongPassword);
					}
				} else if actual_crc != expected_crc {
					return Err(if rec.encrypted {
						Error::WrongPassword
					} else {
						Error::Malformed(format!("RAR member '{}' CRC-32 mismatch", rec.path))
					});
				}
			}

			if current == index {
				return Ok(output);
			}
		}

		Err(Error::Malformed("failed to extract RAR member".into()))
	}
}

fn map_decrypt_err(err: Error, encrypted: bool) -> Error {
	if encrypted {
		match err {
			Error::TooLarge(_) | Error::Unsupported(_) => err,
			_ => Error::WrongPassword,
		}
	} else {
		err
	}
}

// ──────────────────────────────────────────────────────────────────────────────
// RAR5 Encryption (PBKDF2-HMAC-SHA256 + AES-256-CBC)
// ──────────────────────────────────────────────────────────────────────────────

struct Rar5Keys {
	aes_key:   [u8; 32],
	hash_key:  [u8; 32],
	psw_check: [u8; 8],
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
	type HmacSha256 = Hmac<Sha256>;
	let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
	mac.update(data);
	let mut out = [0u8; 32];
	out.copy_from_slice(&mac.finalize().into_bytes());
	out
}

fn hmac_sha256_pair(key: &[u8], a: &[u8], b: &[u8]) -> [u8; 32] {
	type HmacSha256 = Hmac<Sha256>;
	let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
	mac.update(a);
	mac.update(b);
	let mut out = [0u8; 32];
	out.copy_from_slice(&mac.finalize().into_bytes());
	out
}

/// Derives RAR5 AES-256 key, HMAC hash key, and 8-byte password check value.
fn derive_rar5_keys(password: &str, salt: &[u8; 16], kdf_count: u8) -> Result<Rar5Keys, Error> {
	if kdf_count > MAX_RAR5_KDF_COUNT {
		return Err(Error::Unsupported(format!("RAR5 KDF count {kdf_count} exceeds safety limit")));
	}
	let iterations = 1usize << kdf_count;
	let pw = password.as_bytes();
	let mut u = hmac_sha256_pair(pw, salt, &[0, 0, 0, 1]);
	let mut t = u;
	let mut aes_key = [0u8; 32];
	let mut hash_key = [0u8; 32];
	if iterations == 1 {
		aes_key = t;
	}
	for step in 1..(iterations + 32) {
		u = hmac_sha256(pw, &u);
		for (acc, byte) in t.iter_mut().zip(u.iter()) {
			*acc ^= *byte;
		}
		if step + 1 == iterations {
			aes_key = t;
		} else if step + 1 == iterations + 16 {
			hash_key = t;
		}
	}
	let mut psw_check = [0u8; 8];
	for (i, &b) in t.iter().enumerate() {
		psw_check[i & 7] ^= b;
	}
	Ok(Rar5Keys { aes_key, hash_key, psw_check })
}

fn verify_rar5_psw_check(
	derived: [u8; 8],
	stored_check: [u8; 8],
	stored_csum: [u8; 4],
) -> Result<(), Error> {
	let digest = Sha256::digest(stored_check);
	if digest[..4] == stored_csum && !ct_eq(&derived, &stored_check) {
		return Err(Error::WrongPassword);
	}
	Ok(())
}

/// Decrypts `ciphertext` (length must be a multiple of 16) with AES-256-CBC.
fn aes256_cbc_decrypt(key: &[u8; 32], iv: &[u8; 16], ciphertext: &[u8]) -> Result<Vec<u8>, Error> {
	if !ciphertext.len().is_multiple_of(16) {
		return Err(Error::Malformed("RAR5 AES ciphertext not 16-byte aligned".into()));
	}
	let cipher = Aes256::new(&Array::from(*key));
	let mut out = ciphertext.to_vec();
	let mut prev = *iv;
	for chunk in out.as_chunks_mut::<16>().0 {
		let saved = *chunk;
		let mut block = Array::from(saved);
		cipher.decrypt_block(&mut block);
		for ((dst, &dec), &p) in chunk.iter_mut().zip(block.iter()).zip(prev.iter()) {
			*dst = dec ^ p;
		}
		prev = saved;
	}
	Ok(out)
}

// ──────────────────────────────────────────────────────────────────────────────
// RAR5 Container Parser
// ──────────────────────────────────────────────────────────────────────────────

fn parse_rar5(
	bytes: &[u8],
	marker: usize,
	limits: Limits,
	password: Option<&str>,
) -> Result<(Vec<RarRecord>, Vec<Entry>), Error> {
	let mut records = Vec::new();
	let mut entries = Vec::new();
	let mut total_size = 0u64;
	let mut offset = marker + RAR5_MARKER.len();
	let mut saw_main = false;
	let mut header_key: Option<[u8; 32]> = None;

	while offset < bytes.len() {
		let (header_buf, header_body_start, header_body_end, data_start, is_encrypted_hdr) =
			if let Some(key) = &header_key {
				if offset + 32 > bytes.len() {
					return Err(Error::Malformed("truncated encrypted RAR5 header".into()));
				}
				let iv: [u8; 16] = bytes[offset..offset + 16].try_into().expect("16 bytes");
				let cipher_start = offset + 16;
				let first_block =
					aes256_cbc_decrypt(key, &iv, &bytes[cipher_start..cipher_start + 16])?;
				let expected_crc = u32_le(&first_block, 0).unwrap_or(0);
				let mut size_cur = 4usize;
				let header_size =
					read_vint(&first_block, &mut size_cur, 16).map_err(|_| Error::WrongPassword)?;
				if header_size > MAX_RAR5_HEADER {
					return Err(Error::WrongPassword);
				}
				let plain_end = size_cur
					.checked_add(header_size as usize)
					.ok_or(Error::WrongPassword)?;
				let enc_len = plain_end.next_multiple_of(16);
				let enc_end = cipher_start
					.checked_add(enc_len)
					.ok_or(Error::WrongPassword)?;
				if enc_end > bytes.len() {
					return Err(Error::WrongPassword);
				}
				let decrypted = aes256_cbc_decrypt(key, &iv, &bytes[cipher_start..enc_end])?;
				if crc32(&decrypted[4..plain_end]) != expected_crc {
					return Err(Error::WrongPassword);
				}
				(Cow::Owned(decrypted), size_cur, plain_end, enc_end, true)
			} else {
				if offset + 5 > bytes.len() {
					return Err(Error::Malformed("truncated RAR5 header".into()));
				}
				let expected_crc = u32_le(bytes, offset).unwrap_or(0);
				let size_at = offset + 4;
				let mut size_cur = size_at;
				let header_size = read_vint(bytes, &mut size_cur, bytes.len())?;
				if header_size > MAX_RAR5_HEADER {
					return Err(Error::Malformed("RAR5 header exceeds limit".into()));
				}
				let header_end = size_cur
					.checked_add(header_size as usize)
					.ok_or_else(|| Error::Malformed("RAR5 header overflow".into()))?;
				if header_end > bytes.len() {
					return Err(Error::Malformed("truncated RAR5 header".into()));
				}
				if crc32(&bytes[size_at..header_end]) != expected_crc {
					return Err(Error::Malformed("RAR5 header CRC-32 mismatch".into()));
				}
				(Cow::Borrowed(bytes), size_cur, header_end, header_end, false)
			};

		let h = header_buf.as_ref();
		let mut cursor = header_body_start;
		let hdr_type = read_vint(h, &mut cursor, header_body_end)?;
		let flags = read_vint(h, &mut cursor, header_body_end)?;
		let extra_size = if flags & 1 != 0 {
			read_vint(h, &mut cursor, header_body_end)? as usize
		} else {
			0
		};
		let data_size = if flags & 2 != 0 {
			read_vint(h, &mut cursor, header_body_end)?
		} else {
			0
		};
		if flags & 0x18 != 0 {
			return Err(Error::Unsupported("multi-volume RAR5 archive".into()));
		}
		let data_len = usize::try_from(data_size)
			.map_err(|_| Error::Malformed("RAR5 data size overflow".into()))?;
		let data_end = data_start
			.checked_add(data_len)
			.ok_or_else(|| Error::Malformed("RAR5 data offset overflow".into()))?;
		if data_end > bytes.len() {
			return Err(Error::Malformed("truncated RAR5 data area".into()));
		}
		if extra_size > header_body_end - cursor {
			return Err(Error::Malformed("invalid RAR5 extra area size".into()));
		}
		let extra_start = header_body_end - extra_size;

		match hdr_type {
			4 => {
				// Archive encryption header.
				let enc_ver = read_vint(h, &mut cursor, extra_start)?;
				if enc_ver != 0 {
					return Err(Error::Unsupported(format!("RAR5 encryption version {enc_ver}")));
				}
				let enc_flags = read_vint(h, &mut cursor, extra_start)?;
				if cursor + 17 > extra_start {
					return Err(Error::Malformed("truncated RAR5 encryption header".into()));
				}
				let kdf_count = h[cursor];
				cursor += 1;
				let salt: [u8; 16] = h[cursor..cursor + 16].try_into().expect("16 bytes");
				cursor += 16;
				let psw_check = if enc_flags & 1 != 0 {
					if cursor + 12 > extra_start {
						return Err(Error::Malformed("truncated RAR5 password check".into()));
					}
					let chk: [u8; 8] = h[cursor..cursor + 8].try_into().expect("8 bytes");
					let csum: [u8; 4] = h[cursor + 8..cursor + 12].try_into().expect("4 bytes");
					Some((chk, csum))
				} else {
					None
				};
				let pw = password.ok_or(Error::PasswordRequired)?;
				let keys = derive_rar5_keys(pw, &salt, kdf_count)?;
				if let Some((chk, csum)) = psw_check {
					verify_rar5_psw_check(keys.psw_check, chk, csum)?;
				}
				header_key = Some(keys.aes_key);
			},
			1 => {
				let arch_flags = read_vint(h, &mut cursor, extra_start)?;
				if arch_flags & 1 != 0 {
					return Err(Error::Unsupported("multi-volume RAR5 archive".into()));
				}
				if arch_flags & 2 != 0 {
					let _ = read_vint(h, &mut cursor, extra_start)?;
				}
				saw_main = true;
			},
			2 | 3 => {
				let file_flags = read_vint(h, &mut cursor, extra_start)?;
				let unpacked_size = read_vint(h, &mut cursor, extra_start)?;
				if file_flags & 8 != 0 {
					return Err(Error::Unsupported("RAR5 unknown unpacked size".into()));
				}
				let _attrs = read_vint(h, &mut cursor, extra_start)?;
				let mut modified = if file_flags & 2 != 0 {
					if cursor + 4 > extra_start {
						return Err(Error::Malformed("truncated RAR5 mtime".into()));
					}
					let t = i64::from(u32_le(h, cursor).unwrap_or(0));
					cursor += 4;
					Some(t)
				} else {
					None
				};
				let data_crc = if file_flags & 4 != 0 {
					if cursor + 4 > extra_start {
						return Err(Error::Malformed("truncated RAR5 CRC-32".into()));
					}
					let c = u32_le(h, cursor).unwrap_or(0);
					cursor += 4;
					Some(c)
				} else {
					None
				};
				let comp = read_vint(h, &mut cursor, extra_start)?;
				let mut comp_ver = (comp & 0x3f) as u8;
				if comp_ver == 1 && comp & 0x10_0000 != 0 {
					comp_ver = 0;
				}
				let solid = comp & 0x40 != 0;
				let method = ((comp >> 7) & 7) as u8;
				let dict_pow = ((comp >> 10) & 0x1f) as u32;
				let mut dict_size = (128u64 * 1024).checked_shl(dict_pow).unwrap_or(u64::MAX);
				if (comp & 0x3f) == 1 {
					let frac = (comp >> 15) & 0x1f;
					dict_size = dict_size.saturating_add((dict_size / 32).saturating_mul(frac));
				}
				if dict_size > MAX_DICT_SIZE {
					return Err(Error::TooLarge(
						stencil_i18n::tr!("error.it_exceeds_the_size_limit").into_owned(),
					));
				}
				let _host_os = read_vint(h, &mut cursor, extra_start)?;
				let name_size = read_vint(h, &mut cursor, extra_start)?;
				let name_end = usize::try_from(name_size)
					.ok()
					.and_then(|size| cursor.checked_add(size))
					.filter(|&end| end <= extra_start)
					.ok_or_else(|| Error::Malformed("truncated RAR5 file name".into()))?;
				let raw_name = std::str::from_utf8(&h[cursor..name_end])
					.map_err(|_| Error::Malformed("invalid UTF-8 in RAR5 name".into()))?
					.to_owned();

				let mut link_target: Option<String> = None;
				let mut rar5_enc: Option<Rar5FileEnc> = None;
				let mut ecur = extra_start;
				while ecur < header_body_end {
					let rec_size = read_vint(h, &mut ecur, header_body_end)? as usize;
					let rec_end = ecur
						.checked_add(rec_size)
						.ok_or_else(|| Error::Malformed("RAR5 extra record overflow".into()))?;
					if rec_end > header_body_end {
						return Err(Error::Malformed("truncated RAR5 extra record".into()));
					}
					let rec_type = read_vint(h, &mut ecur, rec_end)?;
					match rec_type {
						1 => {
							// File encryption extra record.
							let enc_ver = read_vint(h, &mut ecur, rec_end)?;
							if enc_ver != 0 {
								return Err(Error::Unsupported(format!(
									"RAR5 file encryption version {enc_ver}"
								)));
							}
							let enc_flags = read_vint(h, &mut ecur, rec_end)?;
							if ecur + 33 > rec_end {
								return Err(Error::Malformed("truncated RAR5 file encryption".into()));
							}
							let kdf_count = h[ecur];
							ecur += 1;
							let salt: [u8; 16] = h[ecur..ecur + 16].try_into().expect("16 bytes");
							ecur += 16;
							let iv: [u8; 16] = h[ecur..ecur + 16].try_into().expect("16 bytes");
							ecur += 16;
							let psw_check = if enc_flags & 1 != 0 {
								if ecur + 12 > rec_end {
									return Err(Error::Malformed("truncated RAR5 file psw check".into()));
								}
								let chk: [u8; 8] = h[ecur..ecur + 8].try_into().expect("8 bytes");
								let csum: [u8; 4] = h[ecur + 8..ecur + 12].try_into().expect("4 bytes");
								Some((chk, csum))
							} else {
								None
							};
							rar5_enc = Some(Rar5FileEnc {
								kdf_count,
								salt,
								iv,
								psw_check,
								use_mac: enc_flags & 2 != 0,
							});
						},
						3 => {
							let tflags = read_vint(h, &mut ecur, rec_end)?;
							if tflags & 2 != 0 {
								if tflags & 1 != 0 && ecur + 4 <= rec_end {
									modified = Some(i64::from(u32_le(h, ecur).unwrap_or(0)));
								} else if ecur + 8 <= rec_end {
									let ticks = u64::from(u32_le(h, ecur).unwrap_or(0))
										| (u64::from(u32_le(h, ecur + 4).unwrap_or(0)) << 32);
									modified = windows_filetime_to_unix(ticks);
								}
							}
						},
						5 => {
							let _rtype = read_vint(h, &mut ecur, rec_end)?;
							let _rflags = read_vint(h, &mut ecur, rec_end)?;
							let tsize = read_vint(h, &mut ecur, rec_end)?;
							if let Some(target_end) = usize::try_from(tsize)
								.ok()
								.and_then(|size| ecur.checked_add(size))
								.filter(|&end| end <= rec_end)
							{
								link_target =
									Some(String::from_utf8_lossy(&h[ecur..target_end]).into_owned());
							}
						},
						_ => {},
					}
					ecur = rec_end;
				}

				if hdr_type == 2 {
					let path = normalize_path(&raw_name);
					if !path.is_empty() {
						let is_dir = file_flags & 1 != 0;
						let kind = if link_target.is_some() {
							EntryKind::Symlink
						} else if is_dir {
							EntryKind::Directory
						} else {
							EntryKind::File
						};
						let entry_size = if kind == EntryKind::File {
							unpacked_size
						} else {
							0
						};
						check_entry_count(entries.len() + 1, limits)?;
						total_size = total_size.saturating_add(entry_size);
						check_total_size(total_size, limits)?;

						let file_encrypted = rar5_enc.is_some();
						let entry_encrypted = file_encrypted || is_encrypted_hdr;
						let entry_method = if method == 0 {
							Method::Stored
						} else {
							Method::Lzss
						};
						let index = records.len();
						records.push(RarRecord {
							format: 5,
							path: path.clone(),
							kind,
							data_start,
							packed_size: data_len,
							unpacked_size: entry_size,
							method,
							version: comp_ver,
							dict_size: dict_size as usize,
							solid,
							crc: data_crc,
							encrypted: file_encrypted,
							rar5_enc,
						});
						entries.push(Entry::new(
							path,
							kind,
							entry_size,
							(kind == EntryKind::File).then_some(data_len as u64),
							entry_method,
							entry_encrypted,
							modified,
							link_target,
							index,
						));
					}
				}
			},
			5 => {
				let end_flags = read_vint(h, &mut cursor, extra_start)?;
				if end_flags & 1 != 0 {
					return Err(Error::Unsupported("multi-volume RAR5 archive".into()));
				}
				break;
			},
			other if flags & 4 == 0 => {
				return Err(Error::Unsupported(format!("RAR5 header type {other}")));
			},
			_ => {},
		}
		offset = data_end;
	}

	if !saw_main {
		return Err(Error::Malformed("RAR5 main header is missing".into()));
	}
	Ok((records, entries))
}

// ──────────────────────────────────────────────────────────────────────────────
// RAR4 Container Parser
// ──────────────────────────────────────────────────────────────────────────────

fn parse_rar4(
	bytes: &[u8],
	marker: usize,
	limits: Limits,
	password: Option<&str>,
) -> Result<(Vec<RarRecord>, Vec<Entry>), Error> {
	let mut records = Vec::new();
	let mut entries = Vec::new();
	let mut total_size = 0u64;
	let mut offset = marker + RAR4_MARKER.len();
	let mut saw_main = false;

	while offset < bytes.len() {
		if offset + 7 > bytes.len() {
			return Err(Error::Malformed("truncated RAR4 base header".into()));
		}
		let header_crc = u16_le(bytes, offset).unwrap_or(0);
		let hdr_type = bytes[offset + 2];
		let flags = u16_le(bytes, offset + 3).unwrap_or(0);
		let header_size = usize::from(u16_le(bytes, offset + 5).unwrap_or(0));
		if header_size < 7 || offset + header_size > bytes.len() {
			return Err(Error::Malformed("invalid RAR4 header size".into()));
		}
		let header_end = offset + header_size;
		if (crc32(&bytes[offset + 2..header_end]) & 0xffff) as u16 != header_crc {
			return Err(Error::Malformed("RAR4 header CRC mismatch".into()));
		}
		let mut cursor = offset + 7;
		let mut data_size = 0u64;
		if flags & 0x8000 != 0 {
			if cursor + 4 > header_end {
				return Err(Error::Malformed("truncated RAR4 additional size".into()));
			}
			data_size = u64::from(u32_le(bytes, cursor).unwrap_or(0));
			cursor += 4;
		}
		let data_start = header_end;
		let mut data_end = data_start
			.checked_add(
				usize::try_from(data_size)
					.map_err(|_| Error::Malformed("RAR4 size overflow".into()))?,
			)
			.ok_or_else(|| Error::Malformed("RAR4 data offset overflow".into()))?;
		if data_end > bytes.len() {
			return Err(Error::Malformed("truncated RAR4 data area".into()));
		}

		match hdr_type {
			0x73 => {
				if flags & 1 != 0 {
					return Err(Error::Unsupported("multi-volume RAR4 archive".into()));
				}
				if flags & 0x80 != 0 {
					return Err(if password.is_none() {
						Error::PasswordRequired
					} else {
						Error::Unsupported("encrypted RAR4 headers".into())
					});
				}
				saw_main = true;
			},
			0x74 => {
				if cursor + 21 > header_end {
					return Err(Error::Malformed("truncated RAR4 file header".into()));
				}
				let unpacked_low = u64::from(u32_le(bytes, cursor).unwrap_or(0));
				cursor += 4;
				let host_os = bytes[cursor];
				cursor += 1;
				let data_crc = u32_le(bytes, cursor).unwrap_or(0);
				cursor += 4;
				let dos_time = u32_le(bytes, cursor).unwrap_or(0);
				cursor += 4;
				let version = bytes[cursor];
				cursor += 1;
				let method_byte = bytes[cursor];
				cursor += 1;
				let name_size = usize::from(u16_le(bytes, cursor).unwrap_or(0));
				cursor += 2;
				let attrs = u32_le(bytes, cursor).unwrap_or(0);
				cursor += 4;

				let mut packed_size = data_size;
				let mut unpacked_size = unpacked_low;
				if flags & 0x100 != 0 {
					if cursor + 8 > header_end {
						return Err(Error::Malformed("truncated RAR4 64-bit sizes".into()));
					}
					packed_size |= u64::from(u32_le(bytes, cursor).unwrap_or(0)) << 32;
					cursor += 4;
					unpacked_size |= u64::from(u32_le(bytes, cursor).unwrap_or(0)) << 32;
					cursor += 4;
					let plen = usize::try_from(packed_size)
						.map_err(|_| Error::Malformed("RAR4 packed size overflow".into()))?;
					data_end = data_start
						.checked_add(plen)
						.ok_or_else(|| Error::Malformed("RAR4 data overflow".into()))?;
					if data_end > bytes.len() {
						return Err(Error::Malformed("truncated RAR4 file data".into()));
					}
				}
				if flags & 3 != 0 {
					return Err(Error::Unsupported("multi-volume RAR4 member".into()));
				}
				let encrypted = flags & 4 != 0;
				if !(0x30..=0x35).contains(&method_byte) {
					return Err(Error::Unsupported(format!(
						"RAR4 compression method 0x{method_byte:02x}"
					)));
				}
				if cursor + name_size > header_end {
					return Err(Error::Malformed("truncated RAR4 file name".into()));
				}
				let name_bytes = &bytes[cursor..cursor + name_size];
				let raw_name = if flags & 0x200 != 0 {
					decode_rar4_unicode(name_bytes)?
				} else {
					decode_latin1(name_bytes)
				};
				let modified = dos_datetime_u32(dos_time);
				let path = normalize_path(&raw_name);
				if !path.is_empty() {
					let is_dir = ((flags >> 5) & 7) == 7;
					let is_symlink = host_os == 3 && (attrs & 0xf000) == 0xa000;
					let (kind, link_target, entry_size) = if is_symlink && method_byte == 0x30 {
						let target = decode_latin1(&bytes[data_start..data_end]);
						(EntryKind::Symlink, Some(target), 0u64)
					} else if is_dir {
						(EntryKind::Directory, None, 0u64)
					} else {
						(EntryKind::File, None, unpacked_size)
					};
					check_entry_count(entries.len() + 1, limits)?;
					total_size = total_size.saturating_add(entry_size);
					check_total_size(total_size, limits)?;

					let method = method_byte - 0x30;
					let entry_method = if method == 0 {
						Method::Stored
					} else {
						Method::Lzss
					};
					let dict_idx = (flags >> 5) & 7;
					let dict_size = if dict_idx == 7 {
						4 * 1024 * 1024
					} else {
						64 * 1024 * (1usize << dict_idx)
					};
					let index = records.len();
					records.push(RarRecord {
						format: 4,
						path: path.clone(),
						kind,
						data_start,
						packed_size: packed_size as usize,
						unpacked_size: entry_size,
						method,
						version,
						dict_size,
						solid: flags & 0x10 != 0,
						crc: Some(data_crc),
						encrypted,
						rar5_enc: None,
					});
					entries.push(Entry::new(
						path,
						kind,
						entry_size,
						(kind == EntryKind::File).then_some(packed_size),
						entry_method,
						encrypted,
						modified,
						link_target,
						index,
					));
				}
			},
			0x7b => {
				if flags & 1 != 0 {
					return Err(Error::Unsupported("multi-volume RAR4 archive".into()));
				}
				break;
			},
			_ => {},
		}
		offset = data_end;
	}

	if !saw_main {
		return Err(Error::Malformed("RAR4 main header is missing".into()));
	}
	Ok((records, entries))
}

fn read_vint(bytes: &[u8], cursor: &mut usize, end: usize) -> Result<u64, Error> {
	let mut value = 0u64;
	let mut shift = 0u32;
	for _ in 0..10 {
		if *cursor >= end {
			return Err(Error::Malformed("truncated RAR5 vint".into()));
		}
		let b = bytes[*cursor];
		*cursor += 1;
		let part = u64::from(b & 0x7f);
		if shift >= 64 || (shift == 63 && part > 1) {
			return Err(Error::Malformed("RAR5 vint overflow".into()));
		}
		value |= part << shift;
		if b & 0x80 == 0 {
			return Ok(value);
		}
		shift += 7;
	}
	Err(Error::Malformed("RAR5 vint too long".into()))
}

fn decode_rar4_unicode(bytes: &[u8]) -> Result<String, Error> {
	let Some(sep_pos) = bytes.iter().position(|&b| b == 0) else {
		return Ok(decode_latin1(bytes));
	};
	let mut sep = sep_pos + 1;
	if sep >= bytes.len() {
		return Ok(decode_latin1(&bytes[..sep_pos]));
	}
	let high_byte = u16::from(bytes[sep]);
	sep += 1;
	let mut dec_pos = 0usize;
	let mut flags = 0u8;
	let mut flag_bits = 0usize;
	let mut units: Vec<u16> = Vec::new();

	while sep < bytes.len() {
		if flag_bits == 0 {
			flags = bytes[sep];
			sep += 1;
			flag_bits = 8;
			if sep >= bytes.len() {
				break;
			}
		}
		match flags >> 6 {
			0 => {
				units.push(u16::from(bytes[sep]));
				sep += 1;
				dec_pos += 1;
			},
			1 => {
				units.push((high_byte << 8) | u16::from(bytes[sep]));
				sep += 1;
				dec_pos += 1;
			},
			2 => {
				if sep + 1 >= bytes.len() {
					return Err(Error::Malformed("truncated RAR4 Unicode name".into()));
				}
				units.push(u16::from_le_bytes([bytes[sep], bytes[sep + 1]]));
				sep += 2;
				dec_pos += 1;
			},
			_ => {
				let raw_count = bytes[sep];
				sep += 1;
				if raw_count & 0x80 != 0 {
					if sep >= bytes.len() {
						return Err(Error::Malformed("truncated RAR4 Unicode correction".into()));
					}
					let corr = bytes[sep];
					sep += 1;
					let count = usize::from(raw_count & 0x7f) + 2;
					for _ in 0..count {
						if dec_pos >= bytes.len() {
							break;
						}
						let low = bytes[dec_pos].wrapping_add(corr);
						units.push((high_byte << 8) | u16::from(low));
						dec_pos += 1;
					}
				} else {
					let count = usize::from(raw_count) + 2;
					for _ in 0..count {
						if dec_pos >= bytes.len() {
							break;
						}
						units.push(u16::from(bytes[dec_pos]));
						dec_pos += 1;
					}
				}
			},
		}
		flags <<= 2;
		flag_bits -= 2;
	}
	Ok(String::from_utf16_lossy(&units))
}

// ──────────────────────────────────────────────────────────────────────────────
// Shared RAR Bit Reader & Canonical Huffman
// ──────────────────────────────────────────────────────────────────────────────

struct RarBits {
	bytes:         Vec<u8>,
	end:           usize,
	pos:           usize,
	bit:           usize,
	block_end:     usize,
	block_end_bit: usize,
}

impl RarBits {
	fn new(packed: &[u8], padding: usize, pad_byte: u8) -> Self {
		let mut bytes = Vec::with_capacity(packed.len() + padding);
		bytes.extend_from_slice(packed);
		bytes.resize(packed.len() + padding, pad_byte);
		Self { bytes, end: packed.len(), pos: 0, bit: 0, block_end: 0, block_end_bit: 0 }
	}

	fn read(&mut self, count: usize) -> Result<u32, Error> {
		if count == 0 {
			return Ok(0);
		}
		if count > 31 {
			return Err(Error::Malformed("RAR invalid bit count".into()));
		}
		let mut value = 0u32;
		let mut left = count;
		while left > 0 {
			if self.pos >= self.end {
				return Err(Error::Malformed("RAR truncated compressed data".into()));
			}
			let take = left.min(8 - self.bit);
			let shift = 8 - self.bit - take;
			let mask = (1u32 << take) - 1;
			let bits = (u32::from(self.bytes[self.pos]) >> shift) & mask;
			value = (value << take) | bits;
			self.bit += take;
			left -= take;
			if self.bit == 8 {
				self.bit = 0;
				self.pos += 1;
			}
		}
		Ok(value)
	}

	const fn align(&mut self) {
		if self.bit != 0 {
			self.pos += 1;
			self.bit = 0;
		}
	}

	fn byte(&mut self) -> Result<u8, Error> {
		if self.bit != 0 || self.pos >= self.end {
			return Err(Error::Malformed("RAR truncated/unaligned compressed data".into()));
		}
		let b = self.bytes[self.pos];
		self.pos += 1;
		Ok(b)
	}

	const fn at_block_end(&self) -> bool {
		self.pos > self.block_end || (self.pos == self.block_end && self.bit >= self.block_end_bit)
	}
}

struct RarHuffman {
	max_bits:     usize,
	counts:       [i32; 16],
	first_code:   [i32; 16],
	first_symbol: [i32; 16],
	symbols:      Vec<i32>,
	ready:        bool,
}

impl RarHuffman {
	fn new(size: usize) -> Self {
		Self {
			max_bits:     15,
			counts:       [0; 16],
			first_code:   [0; 16],
			first_symbol: [0; 16],
			symbols:      vec![0; size],
			ready:        false,
		}
	}

	fn build(&mut self, lengths: &[u8], strict_complete: bool) -> Result<(), Error> {
		self.counts = [0; 16];
		for &len_u8 in lengths {
			let len = usize::from(if strict_complete { len_u8 } else { len_u8 & 15 });
			if len > self.max_bits {
				return Err(Error::Malformed("RAR invalid Huffman code length".into()));
			}
			if len != 0 {
				self.counts[len] += 1;
			}
		}
		let mut code = 0i32;
		let mut sym_pos = 0i32;
		for bits in 1..=self.max_bits {
			code = (code + self.counts[bits - 1]) << 1;
			self.first_code[bits] = code;
			self.first_symbol[bits] = sym_pos;
			sym_pos += self.counts[bits];
		}
		if strict_complete
			&& sym_pos != 0
			&& code + self.counts[self.max_bits] != (1 << self.max_bits)
		{
			return Err(Error::Malformed("RAR incomplete Huffman table".into()));
		}
		let mut next = self.first_symbol;
		for (sym, &len_u8) in lengths.iter().enumerate() {
			let len = usize::from(if strict_complete { len_u8 } else { len_u8 & 15 });
			if len != 0 {
				let slot = next[len] as usize;
				if slot >= self.symbols.len() {
					return Err(Error::Malformed("RAR Huffman table overflow".into()));
				}
				self.symbols[slot] = sym as i32;
				next[len] += 1;
			}
		}
		self.ready = sym_pos != 0;
		Ok(())
	}

	fn decode(&self, bits: &mut RarBits) -> Result<usize, Error> {
		if !self.ready {
			return Err(Error::Malformed("RAR empty Huffman table".into()));
		}
		let mut code = 0i32;
		for len in 1..=self.max_bits {
			code = (code << 1) | (bits.read(1)? as i32);
			let idx = code - self.first_code[len];
			if idx >= 0 && idx < self.counts[len] {
				return Ok(self.symbols[(self.first_symbol[len] + idx) as usize] as usize);
			}
		}
		Err(Error::Malformed("RAR invalid Huffman symbol".into()))
	}
}

// ──────────────────────────────────────────────────────────────────────────────
// RAR5 LZSS / Huffman Decoder
// ──────────────────────────────────────────────────────────────────────────────

struct Rar5Filter {
	kind:     u8,
	channels: usize,
	start:    usize,
	size:     usize,
}

struct Rar5Decoder {
	history:   Vec<u8>,
	reps:      [usize; 4],
	last_len:  usize,
	main:      RarHuffman,
	dist:      RarHuffman,
	align:     RarHuffman,
	length:    RarHuffman,
	use_align: bool,
}

impl Rar5Decoder {
	const ALIGN_SIZE: usize = 16;
	const DIST_SIZE: usize = 80;
	const LEN_PLUS: [usize; 40] = [
		0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3,
		3, 3, 3, 3, 3, 3, 3, 3, 3,
	];
	const LEN_SIZE: usize = 44;
	const MAIN_SIZE: usize = 306;
	const MAX_FILTER_SIZE: usize = 1 << 22;
	const MAX_MATCH: usize = 0x1004;
	const TABLE_SIZE: usize = Self::MAIN_SIZE + Self::DIST_SIZE + Self::ALIGN_SIZE + Self::LEN_SIZE;

	fn new() -> Self {
		Self {
			history:   Vec::new(),
			reps:      [usize::MAX; 4],
			last_len:  0,
			main:      RarHuffman::new(Self::MAIN_SIZE),
			dist:      RarHuffman::new(Self::DIST_SIZE),
			align:     RarHuffman::new(Self::ALIGN_SIZE),
			length:    RarHuffman::new(Self::LEN_SIZE),
			use_align: false,
		}
	}

	fn reset(&mut self) {
		self.history.clear();
		self.reps = [usize::MAX; 4];
		self.last_len = 0;
		self.main = RarHuffman::new(Self::MAIN_SIZE);
		self.dist = RarHuffman::new(Self::DIST_SIZE);
		self.align = RarHuffman::new(Self::ALIGN_SIZE);
		self.length = RarHuffman::new(Self::LEN_SIZE);
		self.use_align = false;
	}

	fn read_tables(&mut self, bits: &mut RarBits, version: u8) -> Result<bool, Error> {
		bits.align();
		let flags = bits.byte()?;
		let mut checksum = flags ^ bits.byte()?;
		let size_bytes = usize::from((flags >> 3) & 3);
		if size_bytes == 3 {
			return Err(Error::Malformed("RAR5 invalid block header".into()));
		}
		let mut block_size = usize::from(bits.byte()?);
		checksum ^= block_size as u8;
		for i in 0..size_bytes {
			let b = bits.byte()?;
			checksum ^= b;
			block_size += usize::from(b) << (8 * (i + 1));
		}
		if checksum != 0x5a {
			return Err(Error::Malformed("RAR5 compressed block checksum mismatch".into()));
		}
		let mut end_bits = usize::from(flags & 7) + 1;
		block_size += end_bits >> 3;
		if block_size == 0 {
			return Err(Error::Malformed("RAR5 empty compressed block".into()));
		}
		block_size -= 1;
		end_bits &= 7;
		bits.block_end = bits.pos + block_size;
		bits.block_end_bit = end_bits;
		let last_block = flags & 0x40 != 0;
		if flags & 0x80 == 0 {
			return Ok(last_block);
		}

		let mut level_lengths = [0u8; 20];
		let mut i = 0usize;
		while i < 20 {
			let len = bits.read(4)? as u8;
			if len == 15 {
				let zeros = bits.read(4)? as usize;
				if zeros != 0 {
					i = (i + zeros + 2).min(20);
					continue;
				}
			}
			level_lengths[i] = len;
			i += 1;
		}
		let mut level = RarHuffman::new(20);
		level.build(&level_lengths, true)?;

		let table_len = if version == 1 {
			Self::TABLE_SIZE
		} else {
			Self::TABLE_SIZE - 16
		};
		let mut compact = vec![0u8; table_len];
		let mut pos = 0usize;
		while pos < table_len {
			let sym = level.decode(bits)?;
			if sym < 16 {
				compact[pos] = sym as u8;
				pos += 1;
				continue;
			}
			let mut extra = ((sym - 16) & 1) * 4;
			extra += extra + 3 + bits.read(extra + 3)? as usize;
			let val = if sym < 18 {
				if pos == 0 {
					return Err(Error::Malformed("RAR5 invalid Huffman repeat".into()));
				}
				compact[pos - 1]
			} else {
				0
			};
			let end = table_len.min(pos + extra);
			compact[pos..end].fill(val);
			pos = end;
		}
		let mut lengths = [0u8; Self::TABLE_SIZE];
		if version == 0 {
			lengths[..Self::MAIN_SIZE + 64].copy_from_slice(&compact[..Self::MAIN_SIZE + 64]);
			lengths[Self::MAIN_SIZE + Self::DIST_SIZE..]
				.copy_from_slice(&compact[Self::MAIN_SIZE + 64..]);
		} else {
			lengths.copy_from_slice(&compact);
		}
		self.main.build(&lengths[..Self::MAIN_SIZE], true)?;
		self
			.dist
			.build(&lengths[Self::MAIN_SIZE..Self::MAIN_SIZE + Self::DIST_SIZE], true)?;
		self.align.build(
			&lengths[Self::MAIN_SIZE + Self::DIST_SIZE
				..Self::MAIN_SIZE + Self::DIST_SIZE + Self::ALIGN_SIZE],
			true,
		)?;
		self
			.length
			.build(&lengths[Self::MAIN_SIZE + Self::DIST_SIZE + Self::ALIGN_SIZE..], true)?;
		self.use_align = lengths
			[Self::MAIN_SIZE + Self::DIST_SIZE..Self::MAIN_SIZE + Self::DIST_SIZE + Self::ALIGN_SIZE]
			.iter()
			.any(|&v| v != 4);
		Ok(last_block)
	}

	fn decode(
		&mut self,
		packed: &[u8],
		unpacked_size: usize,
		dict_size: usize,
		solid: bool,
		version: u8,
	) -> Result<Vec<u8>, Error> {
		if version > 1 {
			return Err(Error::Unsupported(format!("RAR5 compression algorithm version {version}")));
		}
		if !solid {
			self.reset();
		}
		if dict_size < 128 * 1024 {
			return Err(Error::Malformed("RAR5 invalid dictionary size".into()));
		}
		let prior_start = self.history.len().saturating_sub(dict_size);
		let prior = &self.history[prior_start..];
		let out_start = prior.len();
		let out_end = out_start + unpacked_size;
		let mut data = vec![0u8; out_end + Self::MAX_MATCH];
		data[..out_start].copy_from_slice(prior);
		let mut out_pos = out_start;

		let mut filters: Vec<Rar5Filter> = Vec::new();
		let mut bits = RarBits::new(packed, 16, 0xff);
		let mut last_block = self.read_tables(&mut bits, version)?;

		while out_pos < out_end {
			if bits.at_block_end() {
				if bits.pos > bits.block_end
					|| (bits.pos == bits.block_end && bits.bit > bits.block_end_bit)
				{
					return Err(Error::Malformed("RAR5 compressed block overread".into()));
				}
				bits.align();
				if last_block {
					break;
				}
				last_block = self.read_tables(&mut bits, version)?;
				continue;
			}
			let sym = self.main.decode(&mut bits)?;
			if sym < 256 {
				data[out_pos] = sym as u8;
				out_pos += 1;
				continue;
			}
			if sym == 256 {
				let s_bytes = (bits.read(2)? as usize + 1) * 8;
				let mut start = 0usize;
				for shift in (0..s_bytes).step_by(8) {
					start += (bits.read(8)? as usize) << shift;
				}
				let l_bytes = (bits.read(2)? as usize + 1) * 8;
				let mut size = 0usize;
				for shift in (0..l_bytes).step_by(8) {
					size += (bits.read(8)? as usize) << shift;
				}
				let kind = bits.read(3)? as u8;
				let channels = if kind == 0 {
					bits.read(5)? as usize + 1
				} else {
					0
				};
				if kind > 3 {
					return Err(Error::Unsupported(format!("RAR5 filter type {kind}")));
				}
				let rel_start = (out_pos - out_start)
					.checked_add(start)
					.ok_or_else(|| Error::Malformed("RAR5 filter start overflow".into()))?;
				if size > Self::MAX_FILTER_SIZE
					|| rel_start
						.checked_add(size)
						.is_none_or(|e| e > unpacked_size)
				{
					return Err(Error::Malformed("RAR5 invalid filter range".into()));
				}
				filters.push(Rar5Filter { kind, channels, start: rel_start, size });
				continue;
			}

			let length: usize;
			let distance: usize;
			if sym < 262 {
				if sym >= 258 {
					let rep_idx = sym - 258;
					distance = self.reps[rep_idx];
					for i in (1..=rep_idx).rev() {
						self.reps[i] = self.reps[i - 1];
					}
					self.reps[0] = distance;
					let slot = self.length.decode(&mut bits)?;
					length = rar5_slot_len(&mut bits, slot)? + 2;
					self.last_len = length;
				} else {
					distance = self.reps[0];
					length = self.last_len;
					if length == 0 {
						continue;
					}
				}
			} else {
				self.reps[3] = self.reps[2];
				self.reps[2] = self.reps[1];
				self.reps[1] = self.reps[0];
				let slot = sym - 262;
				let mut len = rar5_slot_len(&mut bits, slot)? + 2;
				let mut dslot = self.dist.decode(&mut bits)?;
				if dslot >= 4 {
					let extra_bits = (dslot - 2) >> 1;
					dslot = (2 | (dslot & 1)) << extra_bits;
					if extra_bits < 4 {
						dslot += bits.read(extra_bits)? as usize;
					} else {
						len += Self::LEN_PLUS.get(extra_bits).copied().unwrap_or(3);
						if self.use_align {
							dslot += (bits.read(extra_bits - 4)? as usize) * 16
								+ self.align.decode(&mut bits)?;
						} else {
							dslot += bits.read(extra_bits)? as usize;
						}
					}
				}
				distance = dslot + 1;
				length = len;
				self.reps[0] = distance;
				self.last_len = length;
			}
			if distance == 0 || distance > dict_size || distance > out_pos {
				return Err(Error::Malformed("RAR5 invalid LZ distance".into()));
			}
			if out_pos + length > data.len() {
				return Err(Error::Malformed("RAR5 invalid LZ match length".into()));
			}
			for i in 0..length {
				data[out_pos + i] = data[out_pos + i - distance];
			}
			out_pos += length;
		}

		if out_pos != out_end {
			return Err(Error::Malformed("RAR5 decompressed size mismatch".into()));
		}
		let mut output = data[out_start..out_end].to_vec();
		apply_rar5_filters(&mut output, &filters);
		let hist_start = out_end.saturating_sub(dict_size);
		self.history = data[hist_start..out_end].to_vec();
		Ok(output)
	}
}

fn rar5_slot_len(bits: &mut RarBits, slot: usize) -> Result<usize, Error> {
	if slot < 8 {
		return Ok(slot);
	}
	let count = (slot >> 2) - 1;
	Ok(((4 | (slot & 3)) << count) + bits.read(count)? as usize)
}

fn apply_rar5_filters(output: &mut [u8], filters: &[Rar5Filter]) {
	for f in filters {
		let data = &mut output[f.start..f.start + f.size];
		match f.kind {
			0 => {
				let src = data.to_vec();
				let mut src_pos = 0usize;
				for ch in 0..f.channels {
					let mut prev = 0u8;
					let mut pos = ch;
					while pos < data.len() {
						prev = prev.wrapping_sub(src[src_pos]);
						src_pos += 1;
						data[pos] = prev;
						pos += f.channels;
					}
				}
			},
			1 | 2 => {
				const FILE_SIZE: u32 = 1 << 24;
				let mut pos = 0usize;
				while pos + 4 < data.len() {
					let opcode = data[pos];
					pos += 1;
					if opcode != 0xe8 && (f.kind == 1 || opcode != 0xe9) {
						continue;
					}
					let offset = ((f.start + pos) as u32) & (FILE_SIZE - 1);
					let addr = u32::from_le_bytes(data[pos..pos + 4].try_into().expect("4 bytes"));
					let updated = if addr < FILE_SIZE {
						addr.wrapping_sub(offset)
					} else if addr >= 0u32.wrapping_sub(offset) {
						addr.wrapping_add(FILE_SIZE)
					} else {
						pos += 4;
						continue;
					};
					data[pos..pos + 4].copy_from_slice(&updated.to_le_bytes());
					pos += 4;
				}
			},
			3 => {
				let mut pos = 0usize;
				while pos + 3 < data.len() {
					if data[pos + 3] == 0xeb {
						let inst = u32::from_le_bytes(data[pos..pos + 4].try_into().expect("4 bytes"));
						let delta = ((f.start + pos) >> 2) as u32;
						let addr = (inst & 0xff00_0000) | (inst.wrapping_sub(delta) & 0x00ff_ffff);
						data[pos..pos + 4].copy_from_slice(&addr.to_le_bytes());
					}
					pos += 4;
				}
			},
			_ => {},
		}
	}
}

// ──────────────────────────────────────────────────────────────────────────────
// RAR4 (v2.9) LZ / Huffman Decoder
// ──────────────────────────────────────────────────────────────────────────────

struct Rar4Filter {
	kind:        u8,
	start:       usize,
	size:        usize,
	channels:    usize,
	file_offset: u32,
}

struct Rar4Decoder {
	history:          Vec<u8>,
	old_dists:        [usize; 4],
	last_dist:        usize,
	last_len:         usize,
	prev_low_dist:    usize,
	low_dist_repeats: usize,
	carried_lengths:  [u8; Self::TOTAL_SIZE],
	filter_types:     Vec<u8>,
	filter_lengths:   Vec<usize>,
	last_filter:      usize,
}

impl Rar4Decoder {
	const DIST_SIZE: usize = 60;
	const LEN_BASE: [usize; 28] = [
		0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 20, 24, 28, 32, 40, 48, 56, 64, 80, 96, 112, 128,
		160, 192, 224,
	];
	const LEN_BITS: [usize; 28] =
		[0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5];
	const LEN_SIZE: usize = 28;
	const LOW_DIST_SIZE: usize = 17;
	const MAIN_SIZE: usize = 299;
	const SHORT_DIST_BASE: [usize; 8] = [0, 4, 8, 16, 32, 64, 128, 192];
	const SHORT_DIST_BITS: [usize; 8] = [2, 2, 3, 4, 5, 6, 6, 6];
	const TOTAL_SIZE: usize =
		Self::MAIN_SIZE + Self::DIST_SIZE + Self::LOW_DIST_SIZE + Self::LEN_SIZE;

	fn dist_tables() -> ([usize; 60], [usize; 60]) {
		const COUNTS: [usize; 19] = [4, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 14, 0, 12];
		let mut base = [0usize; 60];
		let mut bits = [0usize; 60];
		let mut dist = 0usize;
		let mut slot = 0usize;
		for (b, &cnt) in COUNTS.iter().enumerate() {
			for _ in 0..cnt {
				base[slot] = dist;
				bits[slot] = b;
				dist += 1usize << b;
				slot += 1;
			}
		}
		(base, bits)
	}

	const fn new() -> Self {
		Self {
			history:          Vec::new(),
			old_dists:        [0; 4],
			last_dist:        0,
			last_len:         0,
			prev_low_dist:    0,
			low_dist_repeats: 0,
			carried_lengths:  [0; Self::TOTAL_SIZE],
			filter_types:     Vec::new(),
			filter_lengths:   Vec::new(),
			last_filter:      0,
		}
	}

	fn reset(&mut self) {
		self.history.clear();
		self.old_dists = [0; 4];
		self.last_dist = 0;
		self.last_len = 0;
		self.prev_low_dist = 0;
		self.low_dist_repeats = 0;
		self.carried_lengths = [0; Self::TOTAL_SIZE];
		self.filter_types.clear();
		self.filter_lengths.clear();
		self.last_filter = 0;
	}

	fn decode(
		&mut self,
		packed: &[u8],
		unpacked_size: usize,
		dict_size: usize,
		solid: bool,
		version: u8,
	) -> Result<Vec<u8>, Error> {
		if version < 29 {
			return Err(Error::Unsupported(format!("RAR4 compression algorithm version {version}")));
		}
		if !solid {
			self.reset();
		}
		let (dist_base, dist_bits) = Self::dist_tables();
		let prior_start = self.history.len().saturating_sub(dict_size);
		let prior = &self.history[prior_start..];
		let out_start = prior.len();
		let out_end = out_start + unpacked_size;
		let mut output = vec![0u8; out_end + 260];
		output[..out_start].copy_from_slice(prior);
		let mut out_pos = out_start;

		let mut bits = RarBits::new(packed, 4, 0);
		let mut main = RarHuffman::new(Self::MAIN_SIZE);
		let mut dist_dec = RarHuffman::new(Self::DIST_SIZE);
		let mut low_dist_dec = RarHuffman::new(Self::LOW_DIST_SIZE);
		let mut len_dec = RarHuffman::new(Self::LEN_SIZE);
		let mut filters: Vec<Rar4Filter> = Vec::new();

		self.read_tables(&mut bits, &mut main, &mut dist_dec, &mut low_dist_dec, &mut len_dec)?;

		while out_pos < out_end {
			let sym = main.decode(&mut bits)?;
			if sym < 256 {
				output[out_pos] = sym as u8;
				out_pos += 1;
			} else if sym >= 271 {
				let slot = sym - 271;
				let mut length = Self::LEN_BASE[slot] + 3 + bits.read(Self::LEN_BITS[slot])? as usize;
				let dslot = dist_dec.decode(&mut bits)?;
				let mut distance = dist_base[dslot] + 1;
				let extra = dist_bits[dslot];
				if extra != 0 {
					if dslot > 9 {
						if extra > 4 {
							distance += (bits.read(extra - 4)? as usize) * 16;
						}
						if self.low_dist_repeats > 0 {
							self.low_dist_repeats -= 1;
							distance += self.prev_low_dist;
						} else {
							let low = low_dist_dec.decode(&mut bits)?;
							if low == 16 {
								self.low_dist_repeats = 15;
								distance += self.prev_low_dist;
							} else {
								distance += low;
								self.prev_low_dist = low;
							}
						}
					} else {
						distance += bits.read(extra)? as usize;
					}
				}
				if distance >= 0x2000 {
					length += 1;
				}
				if distance >= 0x40000 {
					length += 1;
				}
				self.remember_dist(distance);
				self.last_dist = distance;
				self.last_len = length;
				rar4_copy_match(&mut output, &mut out_pos, out_end, dict_size, distance, length)?;
			} else if sym == 256 {
				if bits.read(1)? != 0 {
					self.read_tables(
						&mut bits,
						&mut main,
						&mut dist_dec,
						&mut low_dist_dec,
						&mut len_dec,
					)?;
				} else {
					let new_table = bits.read(1)? != 0;
					if new_table {
						self.read_tables(
							&mut bits,
							&mut main,
							&mut dist_dec,
							&mut low_dist_dec,
							&mut len_dec,
						)?;
					}
					break;
				}
			} else if sym == 257 {
				let filter = self.read_filter(&mut bits, out_pos - out_start, unpacked_size)?;
				filters.push(filter);
			} else if sym == 258 {
				if self.last_len != 0 {
					rar4_copy_match(
						&mut output,
						&mut out_pos,
						out_end,
						dict_size,
						self.last_dist,
						self.last_len,
					)?;
				}
			} else if sym < 263 {
				let idx = sym - 259;
				let distance = self.old_dists[idx];
				for i in (1..=idx).rev() {
					self.old_dists[i] = self.old_dists[i - 1];
				}
				self.old_dists[0] = distance;
				let slot = len_dec.decode(&mut bits)?;
				let length = Self::LEN_BASE[slot] + 2 + bits.read(Self::LEN_BITS[slot])? as usize;
				self.last_dist = distance;
				self.last_len = length;
				rar4_copy_match(&mut output, &mut out_pos, out_end, dict_size, distance, length)?;
			} else {
				let slot = sym - 263;
				let distance =
					Self::SHORT_DIST_BASE[slot] + 1 + bits.read(Self::SHORT_DIST_BITS[slot])? as usize;
				self.remember_dist(distance);
				self.last_dist = distance;
				self.last_len = 2;
				rar4_copy_match(&mut output, &mut out_pos, out_end, dict_size, distance, 2)?;
			}
		}

		if out_pos != out_end {
			return Err(Error::Malformed("RAR4 decompressed size mismatch".into()));
		}
		let mut extracted = output[out_start..out_end].to_vec();
		apply_rar4_filters(&mut extracted, &filters);
		let hist_start = out_end.saturating_sub(dict_size);
		self.history = output[hist_start..out_end].to_vec();
		Ok(extracted)
	}

	const fn remember_dist(&mut self, dist: usize) {
		self.old_dists[3] = self.old_dists[2];
		self.old_dists[2] = self.old_dists[1];
		self.old_dists[1] = self.old_dists[0];
		self.old_dists[0] = dist;
	}

	fn read_tables(
		&mut self,
		bits: &mut RarBits,
		main: &mut RarHuffman,
		dist_dec: &mut RarHuffman,
		low_dist_dec: &mut RarHuffman,
		len_dec: &mut RarHuffman,
	) -> Result<(), Error> {
		bits.align();
		if bits.read(1)? != 0 {
			return Err(Error::Unsupported("RAR4 PPMd compressed block".into()));
		}
		let keep_prev = bits.read(1)? != 0;
		self.prev_low_dist = 0;
		self.low_dist_repeats = 0;
		if !keep_prev {
			self.carried_lengths = [0; Self::TOTAL_SIZE];
		}

		let mut pre_lengths = [0u8; 20];
		let mut i = 0usize;
		while i < 20 {
			let len = bits.read(4)? as u8;
			if len == 15 {
				let zeros = bits.read(4)? as usize;
				if zeros != 0 {
					let count = zeros + 2;
					for _ in 0..count {
						if i < 20 {
							pre_lengths[i] = 0;
							i += 1;
						}
					}
					continue;
				}
			}
			pre_lengths[i] = len;
			i += 1;
		}
		let mut pre_table = RarHuffman::new(20);
		pre_table.build(&pre_lengths, false)?;

		let mut lengths = [0u8; Self::TOTAL_SIZE];
		let mut pos = 0usize;
		while pos < Self::TOTAL_SIZE {
			let sym = pre_table.decode(bits)?;
			if sym < 16 {
				lengths[pos] = ((sym as u8) + self.carried_lengths[pos]) & 15;
				pos += 1;
			} else if sym == 16 || sym == 17 {
				let count =
					bits.read(if sym == 16 { 3 } else { 7 })? as usize + if sym == 16 { 3 } else { 11 };
				let val = if pos == 0 { 0 } else { lengths[pos - 1] };
				for _ in 0..count {
					if pos < Self::TOTAL_SIZE {
						lengths[pos] = val;
						pos += 1;
					}
				}
			} else {
				let count =
					bits.read(if sym == 18 { 3 } else { 7 })? as usize + if sym == 18 { 3 } else { 11 };
				for _ in 0..count {
					if pos < Self::TOTAL_SIZE {
						lengths[pos] = 0;
						pos += 1;
					}
				}
			}
		}

		let mut off = 0;
		main.build(&lengths[off..off + Self::MAIN_SIZE], false)?;
		off += Self::MAIN_SIZE;
		dist_dec.build(&lengths[off..off + Self::DIST_SIZE], false)?;
		off += Self::DIST_SIZE;
		low_dist_dec.build(&lengths[off..off + Self::LOW_DIST_SIZE], false)?;
		off += Self::LOW_DIST_SIZE;
		len_dec.build(&lengths[off..off + Self::LEN_SIZE], false)?;
		self.carried_lengths = lengths;
		Ok(())
	}

	fn read_filter(
		&mut self,
		bits: &mut RarBits,
		rel_pos: usize,
		unpacked_size: usize,
	) -> Result<Rar4Filter, Error> {
		let first = bits.read(8)? as u8;
		let mut size = usize::from(first & 7) + 1;
		if size == 7 {
			size = bits.read(8)? as usize + 7;
		} else if size == 8 {
			size = bits.read(16)? as usize;
		}
		let mut code = vec![0u8; size];
		for b in &mut code {
			*b = bits.read(8)? as u8;
		}
		let mut vm = VmBits { bytes: &code, pos: 0 };
		let fpos = if first & 0x80 != 0 {
			let raw = vm.read_data()?;
			if raw == 0 {
				self.filter_types.clear();
				self.filter_lengths.clear();
				0
			} else {
				(raw - 1) as usize
			}
		} else {
			self.last_filter
		};
		if fpos > self.filter_types.len() {
			return Err(Error::Malformed("RAR4 invalid filter index".into()));
		}
		self.last_filter = fpos;
		let is_new = fpos == self.filter_types.len();
		let mut start = vm.read_data()? as usize;
		if first & 0x40 != 0 {
			start = start.saturating_add(258);
		}
		start = start.saturating_add(rel_pos);
		let block_size = if first & 0x20 != 0 {
			vm.read_data()? as usize
		} else {
			self.filter_lengths.get(fpos).copied().unwrap_or(0)
		};
		let mut regs = [0i32; 7];
		regs[3] = 0x3c000;
		regs[4] = block_size as i32;
		if first & 0x10 != 0 {
			let mask = vm.read(7)?;
			for (i, reg) in regs.iter_mut().enumerate() {
				if mask & (1 << i) != 0 {
					*reg = vm.read_data()? as i32;
				}
			}
		}
		let kind = if is_new {
			let prog_size = vm.read_data()? as usize;
			let mut prog = vec![0u8; prog_size];
			for b in &mut prog {
				*b = vm.read(8)? as u8;
			}
			let id = identify_rar4_filter(&prog);
			self.filter_types.push(id);
			self.filter_lengths.push(block_size);
			id
		} else {
			self.filter_lengths[fpos] = block_size;
			self.filter_types[fpos]
		};
		if !matches!(kind, 1 | 2 | 6) {
			return Err(Error::Unsupported(format!("RAR4 RarVM filter {kind}")));
		}
		if start
			.checked_add(block_size)
			.is_none_or(|e| e > unpacked_size)
		{
			return Err(Error::Malformed("RAR4 invalid filter range".into()));
		}
		if kind == 6 && !(1..=1024).contains(&regs[0]) {
			return Err(Error::Malformed("RAR4 invalid delta filter channels".into()));
		}
		Ok(Rar4Filter {
			kind,
			start,
			size: block_size,
			channels: regs[0].max(0) as usize,
			file_offset: regs[6] as u32,
		})
	}
}

fn rar4_copy_match(
	output: &mut [u8],
	out_pos: &mut usize,
	out_end: usize,
	dict_size: usize,
	distance: usize,
	length: usize,
) -> Result<(), Error> {
	if distance == 0 || distance > dict_size || distance > *out_pos {
		return Err(Error::Malformed("RAR4 invalid LZ distance".into()));
	}
	let take = length.min(out_end - *out_pos);
	for i in 0..take {
		output[*out_pos + i] = output[*out_pos + i - distance];
	}
	*out_pos += take;
	Ok(())
}

struct VmBits<'a> {
	bytes: &'a [u8],
	pos:   usize,
}

impl VmBits<'_> {
	fn read(&mut self, count: usize) -> Result<u32, Error> {
		let mut value = 0u32;
		let mut left = count;
		while left > 0 {
			let byte_pos = self.pos >> 3;
			if byte_pos >= self.bytes.len() {
				return Err(Error::Malformed("RAR4 truncated VM bytecode".into()));
			}
			let bit_pos = self.pos & 7;
			let take = left.min(8 - bit_pos);
			let shift = 8 - bit_pos - take;
			let mask = (1u32 << take) - 1;
			value = (value << take) | ((u32::from(self.bytes[byte_pos]) >> shift) & mask);
			self.pos += take;
			left -= take;
		}
		Ok(value)
	}

	fn read_data(&mut self) -> Result<u32, Error> {
		match self.read(2)? {
			0 => self.read(4),
			1 => {
				let first = self.read(4)?;
				if first == 0 {
					Ok(self.read(8)? | 0xffff_ff00)
				} else {
					Ok((first << 4) | self.read(4)?)
				}
			},
			2 => self.read(16),
			_ => Ok((self.read(16)? << 16) | self.read(16)?),
		}
	}
}

fn identify_rar4_filter(prog: &[u8]) -> u8 {
	let sum = crc32(prog);
	match (prog.len(), sum) {
		(53, 0xad57_6887) => 1,
		(57, 0x3cd7_e57e) => 2,
		(29, 0x0e06_077d) => 6,
		(120, 0x3769_893f) => 3,
		(149, 0x1c2c_5dc8) => 4,
		(216, 0xbc85_e701) => 5,
		(40, 0x46b9_c560) => 7,
		_ => 0,
	}
}

fn apply_rar4_filters(output: &mut [u8], filters: &[Rar4Filter]) {
	for f in filters {
		let data = &mut output[f.start..f.start + f.size];
		if f.kind == 6 {
			let src = data.to_vec();
			let mut src_pos = 0usize;
			for ch in 0..f.channels {
				let mut prev = 0u8;
				let mut pos = ch;
				while pos < data.len() {
					prev = prev.wrapping_sub(src[src_pos]);
					src_pos += 1;
					data[pos] = prev;
					pos += f.channels;
				}
			}
			continue;
		}
		let cmp_opcode = if f.kind == 2 { 0xe9 } else { 0xe8 };
		let mut pos = 0usize;
		while pos + 4 < data.len() {
			let opcode = data[pos];
			pos += 1;
			if opcode != 0xe8 && opcode != cmp_opcode {
				continue;
			}
			let offset = (pos as u32).wrapping_add(f.file_offset);
			let addr = i32::from_le_bytes(data[pos..pos + 4].try_into().expect("4 bytes"));
			if addr < 0 {
				if i64::from(addr) + i64::from(offset) >= 0 {
					let v = (addr as u32).wrapping_add(0x0100_0000);
					data[pos..pos + 4].copy_from_slice(&v.to_le_bytes());
				}
			} else if addr - 0x0100_0000 < 0 {
				let v = (addr as u32).wrapping_sub(offset);
				data[pos..pos + 4].copy_from_slice(&v.to_le_bytes());
			}
			pos += 4;
		}
	}
}
