//! PDF Standard Security Handler and pure-Rust decryption primitives
//! (ISO 32000-1 §7.6 and ISO 32000-2 §7.6.4).
//!
//! Supports:
//! - V=1 / V=2 (R=2, R=3) RC4 40–128 bit
//! - V=4 (R=4) RC4 (`V2`) and `AES-128-CBC` (`AESV2`) via crypt filters (`/CF`,
//!   `/StmF`, `/StrF`)
//! - V=5 (R=5, R=6) `AES-256-CBC` (`AESV3`) including Algorithm 2.A / 2.B
//!   hardened password hashing

use sha2::{Digest, Sha256, Sha384, Sha512};

use crate::{
	error::{PdfError, Result},
	object::{Dict, ObjRef},
};

/// Standard 32-byte PDF password padding string (ISO 32000-1 §7.6.3.3).
const PASSWORD_PADDING: [u8; 32] = [
	0x28, 0xbf, 0x4e, 0x5e, 0x4e, 0x75, 0x8a, 0x41, 0x64, 0x00, 0x4e, 0x56, 0xff, 0xfa, 0x01, 0x08,
	0x2e, 0x2e, 0x00, 0xb6, 0xd0, 0x68, 0x3e, 0x80, 0x2f, 0x0c, 0xa9, 0xfe, 0x64, 0x53, 0x69, 0x7a,
];

/// PDF user access permissions bitfield (`/P` entry in `/Encrypt` dictionary).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Permissions(pub u32);

impl Permissions {
	/// Bit 11: Assemble the document (insert, rotate, delete pages, create
	/// bookmarks).
	pub const ASSEMBLE: u32 = 0x0400;
	/// Bit 5: Copy or extract text and graphics.
	pub const COPY: u32 = 0x0010;
	/// Bit 10: Extract text and graphics for accessibility.
	pub const COPY_FOR_ACCESSIBILITY: u32 = 0x0200;
	/// Bit 9: Fill existing interactive form fields.
	pub const FILL_INTERACTIVE_FORMS: u32 = 0x0100;
	/// Bit 6: Add or modify text annotations and fill interactive form fields.
	pub const MODIFY_ANNOTATIONS: u32 = 0x0020;
	/// Bit 4: Modify document contents.
	pub const MODIFY_CONTENTS: u32 = 0x0008;
	/// Bit 3: Print the document (possibly degraded in R >= 3).
	pub const PRINT: u32 = 0x0004;
	/// Bit 12: Print the document at high resolution.
	pub const PRINT_HIGH_QUALITY: u32 = 0x0800;

	/// Returns a permission mask with all permission flags granted (used for
	/// unencrypted documents).
	pub const fn all() -> Self {
		Self(
			Self::PRINT
				| Self::MODIFY_CONTENTS
				| Self::COPY
				| Self::MODIFY_ANNOTATIONS
				| Self::FILL_INTERACTIVE_FORMS
				| Self::COPY_FOR_ACCESSIBILITY
				| Self::ASSEMBLE
				| Self::PRINT_HIGH_QUALITY,
		)
	}

	/// Returns `true` if all bits in `flag` are granted.
	pub const fn has(self, flag: u32) -> bool {
		(self.0 & flag) == flag
	}

	/// Whether printing is permitted.
	pub const fn can_print(self) -> bool {
		self.has(Self::PRINT)
	}

	/// Whether modifying document contents is permitted.
	pub const fn can_modify_contents(self) -> bool {
		self.has(Self::MODIFY_CONTENTS)
	}

	/// Whether copying/extracting text and graphics is permitted.
	pub const fn can_copy(self) -> bool {
		self.has(Self::COPY)
	}

	/// Whether adding or modifying annotations is permitted.
	pub const fn can_modify_annotations(self) -> bool {
		self.has(Self::MODIFY_ANNOTATIONS)
	}

	/// Whether filling interactive form fields is permitted.
	pub const fn can_fill_forms(self) -> bool {
		self.has(Self::FILL_INTERACTIVE_FORMS)
	}

	/// Whether copying text for accessibility is permitted.
	pub const fn can_copy_for_accessibility(self) -> bool {
		self.has(Self::COPY_FOR_ACCESSIBILITY)
	}

	/// Whether assembling (reordering/rotating/deleting pages) is permitted.
	pub const fn can_assemble(self) -> bool {
		self.has(Self::ASSEMBLE)
	}

	/// Whether high-resolution printing is permitted.
	pub const fn can_print_high_quality(self) -> bool {
		self.has(Self::PRINT_HIGH_QUALITY)
	}
}

/// Cipher selected for decrypting PDF strings or streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CipherMethod {
	/// Identity / unencrypted pass-through.
	None,
	/// Per-object RC4 (V=1, V=2, or V=4 `/CFM /V2`).
	Rc4,
	/// Per-object `AES-128-CBC` with `"sAlT"` key derivation (V=4 `/CFM
	/// /AESV2`).
	AesV2,
	/// Direct `AES-256-CBC` with the 32-byte file key (V=5 `/CFM /AESV3`).
	AesV3,
}

/// Authenticated PDF security handler capable of decrypting indirect strings
/// and streams.
#[derive(Clone, Debug)]
pub struct SecurityHandler {
	file_key:         Vec<u8>,
	str_cipher:       CipherMethod,
	stm_cipher:       CipherMethod,
	permissions:      Permissions,
	encrypt_metadata: bool,
	encrypted:        bool,
}

impl SecurityHandler {
	/// Initializes a [`SecurityHandler`] from a PDF `/Encrypt` dictionary, the
	/// first `/ID` entry, and a user/owner password (pass `""` to try the
	/// default empty user password).
	pub fn from_encrypt_dict(encrypt: &Dict, id0: &[u8], password: &str) -> Result<Self> {
		if let Some(filter) = encrypt.get_name("Filter")
			&& filter != "Standard"
		{
			return Err(PdfError::UnsupportedEncryption(format!(
				"unsupported security handler filter `{filter}`"
			)));
		}

		let v = encrypt.get_i64("V").unwrap_or(0);
		let r = encrypt.get_i64("R").unwrap_or(2);
		let p_raw = encrypt.get_i64("P").unwrap_or(-4);
		let permissions = Permissions(p_raw as i32 as u32);
		let encrypt_metadata = encrypt.get_bool("EncryptMetadata").unwrap_or(true);

		let o_entry = encrypt
			.get_bytes("O")
			.ok_or_else(|| PdfError::InvalidPdf("missing /O in /Encrypt dictionary".to_string()))?;
		let u_entry = encrypt
			.get_bytes("U")
			.ok_or_else(|| PdfError::InvalidPdf("missing /U in /Encrypt dictionary".to_string()))?;

		match v {
			1 | 2 | 4 => {
				if o_entry.len() < 32 || u_entry.len() < 32 {
					return Err(PdfError::InvalidPdf(
						"short /O or /U entry in /Encrypt dictionary".to_string(),
					));
				}

				let (str_cipher, stm_cipher, cf_key_len) = if v == 4 {
					resolve_v4_ciphers(encrypt)?
				} else {
					(CipherMethod::Rc4, CipherMethod::Rc4, None)
				};

				let key_len = if v == 1 {
					5usize
				} else if let Some(len) = cf_key_len {
					len
				} else {
					let bits = encrypt
						.get_i64("Length")
						.unwrap_or(if v == 4 { 128 } else { 40 });
					(bits.clamp(40, 128) as usize) / 8
				};

				let pw_bytes = password.as_bytes();
				let file_key = authenticate_r2_r4(
					pw_bytes,
					o_entry,
					u_entry,
					p_raw as i32 as u32,
					id0,
					r,
					key_len,
					encrypt_metadata,
				)
				.ok_or({
					if password.is_empty() {
						PdfError::PasswordRequired
					} else {
						PdfError::InvalidPassword
					}
				})?;

				Ok(Self {
					file_key,
					str_cipher,
					stm_cipher,
					permissions,
					encrypt_metadata,
					encrypted: str_cipher != CipherMethod::None || stm_cipher != CipherMethod::None,
				})
			},
			5 => {
				if r != 5 && r != 6 {
					return Err(PdfError::UnsupportedEncryption(format!(
						"unsupported V=5 encryption revision R={r}"
					)));
				}
				if o_entry.len() < 48 || u_entry.len() < 48 {
					return Err(PdfError::InvalidPdf(
						"short /O or /U entry for V=5 encryption".to_string(),
					));
				}
				let ue = encrypt.get_bytes("UE").ok_or_else(|| {
					PdfError::InvalidPdf("missing /UE in V=5 /Encrypt dictionary".to_string())
				})?;
				let oe = encrypt.get_bytes("OE").ok_or_else(|| {
					PdfError::InvalidPdf("missing /OE in V=5 /Encrypt dictionary".to_string())
				})?;

				let (str_cipher, stm_cipher) = resolve_v5_ciphers(encrypt)?;

				let pw_bytes = &password.as_bytes()[..password.len().min(127)];
				let file_key = authenticate_r5_r6(pw_bytes, o_entry, u_entry, oe, ue, r).ok_or({
					if password.is_empty() {
						PdfError::PasswordRequired
					} else {
						PdfError::InvalidPassword
					}
				})?;

				Ok(Self {
					file_key,
					str_cipher,
					stm_cipher,
					permissions,
					encrypt_metadata,
					encrypted: str_cipher != CipherMethod::None || stm_cipher != CipherMethod::None,
				})
			},
			other => Err(PdfError::UnsupportedEncryption(format!(
				"unsupported encryption algorithm V={other} (R={r})"
			))),
		}
	}

	/// Decrypts a PDF string belonging to indirect object `obj_ref`.
	pub fn decrypt_string(&self, obj_ref: ObjRef, data: &[u8]) -> Vec<u8> {
		self.decrypt_with_cipher(self.str_cipher, obj_ref, data)
	}

	/// Decrypts a PDF stream belonging to indirect object `obj_ref`.
	pub fn decrypt_stream(&self, obj_ref: ObjRef, data: &[u8]) -> Vec<u8> {
		self.decrypt_with_cipher(self.stm_cipher, obj_ref, data)
	}

	/// Returns the document's user access [`Permissions`].
	pub const fn permissions(&self) -> Permissions {
		self.permissions
	}

	/// Returns `true` if string or stream decryption is active.
	pub const fn is_encrypted(&self) -> bool {
		self.encrypted
	}

	/// Returns whether `/Metadata` streams are encrypted (`/EncryptMetadata`,
	/// default `true`).
	pub const fn encrypt_metadata(&self) -> bool {
		self.encrypt_metadata
	}

	/// Applies the selected cipher to `data`.
	fn decrypt_with_cipher(&self, cipher: CipherMethod, obj_ref: ObjRef, data: &[u8]) -> Vec<u8> {
		if data.is_empty() {
			return Vec::new();
		}
		match cipher {
			CipherMethod::None => data.to_vec(),
			CipherMethod::Rc4 => {
				let key = derive_object_key(&self.file_key, obj_ref, false);
				rc4(&key, data)
			},
			CipherMethod::AesV2 => {
				let key = derive_object_key(&self.file_key, obj_ref, true);
				aes_cbc_decrypt_with_iv(&key, data)
			},
			CipherMethod::AesV3 => aes_cbc_decrypt_with_iv(&self.file_key, data),
		}
	}
}

/// Resolves crypt filter ciphers for V=4 (`/CF`, `/StrF`, `/StmF`).
fn resolve_v4_ciphers(encrypt: &Dict) -> Result<(CipherMethod, CipherMethod, Option<usize>)> {
	let cf = encrypt.get_dict("CF");
	let str_name = encrypt.get_name("StrF").unwrap_or("Identity");
	let stm_name = encrypt.get_name("StmF").unwrap_or("Identity");

	let (str_cipher, str_len) = lookup_crypt_filter(cf, str_name, CipherMethod::None)?;
	let (stm_cipher, stm_len) = lookup_crypt_filter(cf, stm_name, CipherMethod::None)?;
	Ok((str_cipher, stm_cipher, stm_len.or(str_len)))
}

/// Resolves crypt filter ciphers for V=5 (`/CF`, `/StrF`, `/StmF`).
fn resolve_v5_ciphers(encrypt: &Dict) -> Result<(CipherMethod, CipherMethod)> {
	let cf = encrypt.get_dict("CF");
	let str_name = encrypt.get_name("StrF").unwrap_or("StdCF");
	let stm_name = encrypt.get_name("StmF").unwrap_or("StdCF");

	let (str_cipher, _) = lookup_crypt_filter(cf, str_name, CipherMethod::AesV3)?;
	let (stm_cipher, _) = lookup_crypt_filter(cf, stm_name, CipherMethod::AesV3)?;
	Ok((str_cipher, stm_cipher))
}

/// Looks up a single named crypt filter inside `/CF`: its cipher and, when
/// `/Length` is present, the V=4 file key length in bytes (5 to 16, the size of
/// the MD5 digest the key is cut from).
fn lookup_crypt_filter(
	cf: Option<&Dict>,
	name: &str,
	default_cipher: CipherMethod,
) -> Result<(CipherMethod, Option<usize>)> {
	if name == "Identity" {
		return Ok((CipherMethod::None, None));
	}
	let Some(entry) = cf.and_then(|d| d.get_dict(name)) else {
		return Ok((default_cipher, None));
	};
	let cfm = entry.get_name("CFM").unwrap_or("None");
	let cipher = match cfm {
		"None" => CipherMethod::None,
		"V2" => CipherMethod::Rc4,
		"AESV2" => CipherMethod::AesV2,
		"AESV3" => CipherMethod::AesV3,
		other => {
			return Err(PdfError::UnsupportedEncryption(format!(
				"unsupported crypt filter method `{other}`"
			)));
		},
	};
	let len = entry.get_i64("Length").filter(|&v| v > 0).map(|v| {
		// Tolerate generators that wrote bit length instead of byte length.
		let bytes = if v >= 40 { v / 8 } else { v };
		bytes.clamp(5, 16) as usize
	});
	Ok((cipher, len))
}

/// Algorithm 1 (ISO 32000-1 §7.6.2): derives the per-object encryption key for
/// RC4 / AESV2.
fn derive_object_key(file_key: &[u8], obj_ref: ObjRef, is_aes: bool) -> Vec<u8> {
	let mut input = Vec::with_capacity(file_key.len() + 9);
	input.extend_from_slice(file_key);
	let num_le = obj_ref.num.to_le_bytes();
	input.extend_from_slice(&num_le[..3]);
	let gen_le = obj_ref.generation.to_le_bytes();
	input.extend_from_slice(&gen_le[..2]);
	if is_aes {
		input.extend_from_slice(b"sAlT");
	}
	let digest = md5(&input);
	let key_len = (file_key.len() + 5).min(16);
	digest[..key_len].to_vec()
}

/// Pads or truncates a password to 32 bytes using [`PASSWORD_PADDING`].
fn pad_password(pw: &[u8]) -> [u8; 32] {
	let mut out = [0u8; 32];
	let copy_len = pw.len().min(32);
	out[..copy_len].copy_from_slice(&pw[..copy_len]);
	if copy_len < 32 {
		out[copy_len..].copy_from_slice(&PASSWORD_PADDING[..32 - copy_len]);
	}
	out
}

/// Algorithm 2 (ISO 32000-1 §7.6.3.3): computes the R=2/3/4 file encryption
/// key.
fn compute_key_r2_r4(
	pw: &[u8],
	o_entry: &[u8],
	p_u32: u32,
	id0: &[u8],
	r: i64,
	key_len: usize,
	encrypt_metadata: bool,
) -> Vec<u8> {
	let padded = pad_password(pw);
	let mut buf = Vec::with_capacity(32 + 32 + 4 + id0.len() + 4);
	buf.extend_from_slice(&padded);
	buf.extend_from_slice(&o_entry[..32]);
	buf.extend_from_slice(&p_u32.to_le_bytes());
	buf.extend_from_slice(id0);
	if r >= 4 && !encrypt_metadata {
		buf.extend_from_slice(&[0xff, 0xff, 0xff, 0xff]);
	}
	let mut digest = md5(&buf);
	if r >= 3 {
		for _ in 0..50 {
			digest = md5(&digest[..key_len]);
		}
	}
	digest[..key_len].to_vec()
}

/// Algorithm 6 (ISO 32000-1 §7.6.3.4): checks whether `pw` is the valid user
/// password for R=2/3/4.
fn verify_user_r2_r4(
	pw: &[u8],
	o_entry: &[u8],
	u_entry: &[u8],
	p_u32: u32,
	id0: &[u8],
	r: i64,
	key_len: usize,
	encrypt_metadata: bool,
) -> Option<Vec<u8>> {
	let key = compute_key_r2_r4(pw, o_entry, p_u32, id0, r, key_len, encrypt_metadata);
	if r == 2 {
		let expected = rc4(&key, &PASSWORD_PADDING);
		if expected.as_slice() == &u_entry[..32] {
			return Some(key);
		}
	} else {
		let mut input = Vec::with_capacity(32 + id0.len());
		input.extend_from_slice(&PASSWORD_PADDING);
		input.extend_from_slice(id0);
		let mut data = md5(&input).to_vec();
		for i in 0u8..20 {
			let step_key: Vec<u8> = key.iter().map(|&b| b ^ i).collect();
			data = rc4(&step_key, &data);
		}
		if data.as_slice() == &u_entry[..16] {
			return Some(key);
		}
	}
	None
}

/// Authenticates either user or owner password for R=2, R=3, or R=4.
fn authenticate_r2_r4(
	pw: &[u8],
	o_entry: &[u8],
	u_entry: &[u8],
	p_u32: u32,
	id0: &[u8],
	r: i64,
	key_len: usize,
	encrypt_metadata: bool,
) -> Option<Vec<u8>> {
	// Try as user password first.
	if let Some(key) =
		verify_user_r2_r4(pw, o_entry, u_entry, p_u32, id0, r, key_len, encrypt_metadata)
	{
		return Some(key);
	}

	// Algorithm 7: try as owner password to recover the user password.
	let padded = pad_password(pw);
	let mut digest = md5(&padded);
	if r >= 3 {
		for _ in 0..50 {
			digest = md5(&digest);
		}
	}
	let rc4_len = if r == 2 { 5 } else { key_len };
	let owner_key = &digest[..rc4_len];

	let recovered_user = if r == 2 {
		rc4(owner_key, &o_entry[..32])
	} else {
		let mut buf = o_entry[..32].to_vec();
		for i in (0u8..20).rev() {
			let step_key: Vec<u8> = owner_key.iter().map(|&b| b ^ i).collect();
			buf = rc4(&step_key, &buf);
		}
		buf
	};

	verify_user_r2_r4(&recovered_user, o_entry, u_entry, p_u32, id0, r, key_len, encrypt_metadata)
}

/// Authenticates user or owner password for V=5 (R=5 and R=6 with Algorithm 2.A
/// / 2.B).
fn authenticate_r5_r6(
	pw: &[u8],
	o_entry: &[u8],
	u_entry: &[u8],
	oe: &[u8],
	ue: &[u8],
	r: i64,
) -> Option<Vec<u8>> {
	let zero_iv = [0u8; 16];

	// 1. Check user password against U[0..32].
	let user_check = compute_r5_r6_hash(pw, &u_entry[32..40], &[], r);
	if user_check.as_slice() == &u_entry[..32] {
		let intermediate = compute_r5_r6_hash(pw, &u_entry[40..48], &[], r);
		let file_key = aes_cbc_decrypt_raw(&intermediate, &zero_iv, ue);
		if file_key.len() >= 32 {
			return Some(file_key[..32].to_vec());
		}
	}

	// 2. Check owner password against O[0..32].
	let owner_check = compute_r5_r6_hash(pw, &o_entry[32..40], &u_entry[..48], r);
	if owner_check.as_slice() == &o_entry[..32] {
		let intermediate = compute_r5_r6_hash(pw, &o_entry[40..48], &u_entry[..48], r);
		let file_key = aes_cbc_decrypt_raw(&intermediate, &zero_iv, oe);
		if file_key.len() >= 32 {
			return Some(file_key[..32].to_vec());
		}
	}

	None
}

/// Computes either the R=5 single SHA-256 hash or the R=6 Algorithm 2.B
/// hardened hash.
fn compute_r5_r6_hash(pw: &[u8], salt: &[u8], u_key: &[u8], r: i64) -> [u8; 32] {
	let mut hasher = Sha256::new();
	hasher.update(pw);
	hasher.update(salt);
	hasher.update(u_key);
	let mut initial = [0u8; 32];
	initial.copy_from_slice(&hasher.finalize());

	if r == 5 {
		return initial;
	}

	// ISO 32000-2 §7.6.4.3.3 Algorithm 2.B.
	let mut k: Vec<u8> = initial.to_vec();
	let mut round = 0usize;
	loop {
		let unit_len = pw.len() + k.len() + u_key.len();
		let mut k1 = Vec::with_capacity(unit_len * 64);
		for _ in 0..64 {
			k1.extend_from_slice(pw);
			k1.extend_from_slice(&k);
			k1.extend_from_slice(u_key);
		}

		let aes_key = &k[..16];
		let aes_iv = &k[16..32];
		let e = aes_128_cbc_encrypt_raw(aes_key, aes_iv, &k1);

		let first16: [u8; 16] = e[..16].try_into().unwrap_or([0; 16]);
		let selector = u128::from_be_bytes(first16) % 3;
		k = match selector {
			0 => Sha256::digest(&e).as_slice().to_vec(),
			1 => Sha384::digest(&e).as_slice().to_vec(),
			_ => Sha512::digest(&e).as_slice().to_vec(),
		};

		round += 1;
		let last = usize::from(*e.last().unwrap_or(&0));
		if round >= 64 && last <= round - 32 {
			break;
		}
	}

	let mut out = [0u8; 32];
	out.copy_from_slice(&k[..32]);
	out
}

// ─────────────────────────────────────────────────────────────────────────────
// Pure-Rust MD5 (RFC 1321)
// ─────────────────────────────────────────────────────────────────────────────

const MD5_S: [u32; 64] = [
	7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
	14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15, 21,
	6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

const MD5_K: [u32; 64] = [
	0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
	0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
	0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
	0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
	0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
	0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
	0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
	0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

/// Computes the 128-bit MD5 digest of `data`.
fn md5(data: &[u8]) -> [u8; 16] {
	let bit_len = (data.len() as u64).wrapping_mul(8);
	let mut msg = Vec::with_capacity(data.len() + 72);
	msg.extend_from_slice(data);
	msg.push(0x80);
	while msg.len() % 64 != 56 {
		msg.push(0);
	}
	msg.extend_from_slice(&bit_len.to_le_bytes());

	let mut a0: u32 = 0x67452301;
	let mut b0: u32 = 0xefcdab89;
	let mut c0: u32 = 0x98badcfe;
	let mut d0: u32 = 0x10325476;

	for chunk in msg.as_chunks::<64>().0 {
		let mut m = [0u32; 16];
		for (word, bytes) in m.iter_mut().zip(chunk.as_chunks::<4>().0) {
			*word = u32::from_le_bytes(*bytes);
		}

		let mut a = a0;
		let mut b = b0;
		let mut c = c0;
		let mut d = d0;

		for i in 0..64 {
			let (f, g) = match i {
				0..=15 => ((b & c) | ((!b) & d), i),
				16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
				32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
				_ => (c ^ (b | (!d)), (7 * i) % 16),
			};
			let temp = a.wrapping_add(f).wrapping_add(MD5_K[i]).wrapping_add(m[g]);
			a = d;
			d = c;
			c = b;
			b = b.wrapping_add(temp.rotate_left(MD5_S[i]));
		}

		a0 = a0.wrapping_add(a);
		b0 = b0.wrapping_add(b);
		c0 = c0.wrapping_add(c);
		d0 = d0.wrapping_add(d);
	}

	let mut out = [0u8; 16];
	out[0..4].copy_from_slice(&a0.to_le_bytes());
	out[4..8].copy_from_slice(&b0.to_le_bytes());
	out[8..12].copy_from_slice(&c0.to_le_bytes());
	out[12..16].copy_from_slice(&d0.to_le_bytes());
	out
}

// ─────────────────────────────────────────────────────────────────────────────
// Pure-Rust RC4
// ─────────────────────────────────────────────────────────────────────────────

/// Encrypts or decrypts `data` with RC4 using `key`.
fn rc4(key: &[u8], data: &[u8]) -> Vec<u8> {
	if key.is_empty() {
		return data.to_vec();
	}
	let mut s = [0u8; 256];
	for (i, slot) in s.iter_mut().enumerate() {
		*slot = i as u8;
	}
	let mut j: u8 = 0;
	for i in 0..256 {
		j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
		s.swap(i, usize::from(j));
	}

	let mut out = Vec::with_capacity(data.len());
	let mut i: u8 = 0;
	j = 0;
	for &byte in data {
		i = i.wrapping_add(1);
		j = j.wrapping_add(s[usize::from(i)]);
		s.swap(usize::from(i), usize::from(j));
		let k = s[usize::from(s[usize::from(i)].wrapping_add(s[usize::from(j)]))];
		out.push(byte ^ k);
	}
	out
}

// ─────────────────────────────────────────────────────────────────────────────
// Pure-Rust AES-128 / AES-256 (FIPS 197) + CBC Mode
// ─────────────────────────────────────────────────────────────────────────────

const AES_SBOX: [u8; 256] = [
	0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
	0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
	0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
	0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
	0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
	0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
	0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
	0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
	0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
	0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
	0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
	0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
	0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
	0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
	0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
	0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

const AES_INV_SBOX: [u8; 256] = [
	0x52, 0x09, 0x6a, 0xd5, 0x30, 0x36, 0xa5, 0x38, 0xbf, 0x40, 0xa3, 0x9e, 0x81, 0xf3, 0xd7, 0xfb,
	0x7c, 0xe3, 0x39, 0x82, 0x9b, 0x2f, 0xff, 0x87, 0x34, 0x8e, 0x43, 0x44, 0xc4, 0xde, 0xe9, 0xcb,
	0x54, 0x7b, 0x94, 0x32, 0xa6, 0xc2, 0x23, 0x3d, 0xee, 0x4c, 0x95, 0x0b, 0x42, 0xfa, 0xc3, 0x4e,
	0x08, 0x2e, 0xa1, 0x66, 0x28, 0xd9, 0x24, 0xb2, 0x76, 0x5b, 0xa2, 0x49, 0x6d, 0x8b, 0xd1, 0x25,
	0x72, 0xf8, 0xf6, 0x64, 0x86, 0x68, 0x98, 0x16, 0xd4, 0xa4, 0x5c, 0xcc, 0x5d, 0x65, 0xb6, 0x92,
	0x6c, 0x70, 0x48, 0x50, 0xfd, 0xed, 0xb9, 0xda, 0x5e, 0x15, 0x46, 0x57, 0xa7, 0x8d, 0x9d, 0x84,
	0x90, 0xd8, 0xab, 0x00, 0x8c, 0xbc, 0xd3, 0x0a, 0xf7, 0xe4, 0x58, 0x05, 0xb8, 0xb3, 0x45, 0x06,
	0xd0, 0x2c, 0x1e, 0x8f, 0xca, 0x3f, 0x0f, 0x02, 0xc1, 0xaf, 0xbd, 0x03, 0x01, 0x13, 0x8a, 0x6b,
	0x3a, 0x91, 0x11, 0x41, 0x4f, 0x67, 0xdc, 0xea, 0x97, 0xf2, 0xcf, 0xce, 0xf0, 0xb4, 0xe6, 0x73,
	0x96, 0xac, 0x74, 0x22, 0xe7, 0xad, 0x35, 0x85, 0xe2, 0xf9, 0x37, 0xe8, 0x1c, 0x75, 0xdf, 0x6e,
	0x47, 0xf1, 0x1a, 0x71, 0x1d, 0x29, 0xc5, 0x89, 0x6f, 0xb7, 0x62, 0x0e, 0xaa, 0x18, 0xbe, 0x1b,
	0xfc, 0x56, 0x3e, 0x4b, 0xc6, 0xd2, 0x79, 0x20, 0x9a, 0xdb, 0xc0, 0xfe, 0x78, 0xcd, 0x5a, 0xf4,
	0x1f, 0xdd, 0xa8, 0x33, 0x88, 0x07, 0xc7, 0x31, 0xb1, 0x12, 0x10, 0x59, 0x27, 0x80, 0xec, 0x5f,
	0x60, 0x51, 0x7f, 0xa9, 0x19, 0xb5, 0x4a, 0x0d, 0x2d, 0xe5, 0x7a, 0x9f, 0x93, 0xc9, 0x9c, 0xef,
	0xa0, 0xe0, 0x3b, 0x4d, 0xae, 0x2a, 0xf5, 0xb0, 0xc8, 0xeb, 0xbb, 0x3c, 0x83, 0x53, 0x99, 0x61,
	0x17, 0x2b, 0x04, 0x7e, 0xba, 0x77, 0xd6, 0x26, 0xe1, 0x69, 0x14, 0x63, 0x55, 0x21, 0x0c, 0x7d,
];

const AES_RCON: [u8; 11] = [0x00, 0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];

/// Expanded AES round keys (supports both AES-128 and AES-256).
struct AesKey {
	rounds:     usize,
	round_keys: Vec<[u8; 16]>,
}

impl AesKey {
	/// Expands a 16-byte (AES-128) or 32-byte (AES-256) key.
	fn new(key: &[u8]) -> Option<Self> {
		let (nk, rounds) = match key.len() {
			16 => (4usize, 10usize),
			32 => (8usize, 14usize),
			_ => return None,
		};
		let total_words = 4 * (rounds + 1);
		let mut w = vec![0u32; total_words];
		for i in 0..nk {
			let b = &key[i * 4..i * 4 + 4];
			w[i] = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
		}
		for i in nk..total_words {
			let mut temp = w[i - 1];
			if i % nk == 0 {
				temp = aes_sub_word(temp.rotate_left(8)) ^ (u32::from(AES_RCON[i / nk]) << 24);
			} else if nk == 8 && i % nk == 4 {
				temp = aes_sub_word(temp);
			}
			w[i] = w[i - nk] ^ temp;
		}
		let mut round_keys = Vec::with_capacity(rounds + 1);
		for r in 0..=rounds {
			let mut rk = [0u8; 16];
			for col in 0..4 {
				let bytes = w[r * 4 + col].to_be_bytes();
				rk[col * 4..col * 4 + 4].copy_from_slice(&bytes);
			}
			round_keys.push(rk);
		}
		Some(Self { rounds, round_keys })
	}

	/// Encrypts a single 16-byte block in place.
	fn encrypt_block(&self, state: &mut [u8; 16]) {
		add_round_key(state, &self.round_keys[0]);
		for round_key in &self.round_keys[1..self.rounds] {
			for b in state.iter_mut() {
				*b = AES_SBOX[usize::from(*b)];
			}
			shift_rows(state);
			mix_columns(state);
			add_round_key(state, round_key);
		}
		for b in state.iter_mut() {
			*b = AES_SBOX[usize::from(*b)];
		}
		shift_rows(state);
		add_round_key(state, &self.round_keys[self.rounds]);
	}

	/// Decrypts a single 16-byte block in place.
	fn decrypt_block(&self, state: &mut [u8; 16]) {
		add_round_key(state, &self.round_keys[self.rounds]);
		for r in (1..self.rounds).rev() {
			inv_shift_rows(state);
			for b in state.iter_mut() {
				*b = AES_INV_SBOX[usize::from(*b)];
			}
			add_round_key(state, &self.round_keys[r]);
			inv_mix_columns(state);
		}
		inv_shift_rows(state);
		for b in state.iter_mut() {
			*b = AES_INV_SBOX[usize::from(*b)];
		}
		add_round_key(state, &self.round_keys[0]);
	}
}

#[inline]
const fn aes_sub_word(word: u32) -> u32 {
	let b = word.to_be_bytes();
	u32::from_be_bytes([
		AES_SBOX[b[0] as usize],
		AES_SBOX[b[1] as usize],
		AES_SBOX[b[2] as usize],
		AES_SBOX[b[3] as usize],
	])
}

#[inline]
fn add_round_key(state: &mut [u8; 16], rk: &[u8; 16]) {
	for (s, k) in state.iter_mut().zip(rk.iter()) {
		*s ^= *k;
	}
}

#[inline]
const fn gf_mul(mut a: u8, mut b: u8) -> u8 {
	let mut acc = 0u8;
	let mut i = 0;
	while i < 8 {
		if (b & 1) != 0 {
			acc ^= a;
		}
		let hi = a & 0x80;
		a <<= 1;
		if hi != 0 {
			a ^= 0x1b;
		}
		b >>= 1;
		i += 1;
	}
	acc
}

const fn shift_rows(s: &mut [u8; 16]) {
	// Row 1: left by 1
	let t = s[1];
	s[1] = s[5];
	s[5] = s[9];
	s[9] = s[13];
	s[13] = t;
	// Row 2: left by 2
	s.swap(2, 10);
	s.swap(6, 14);
	// Row 3: left by 3 (right by 1)
	let t = s[15];
	s[15] = s[11];
	s[11] = s[7];
	s[7] = s[3];
	s[3] = t;
}

const fn inv_shift_rows(s: &mut [u8; 16]) {
	// Row 1: right by 1
	let t = s[13];
	s[13] = s[9];
	s[9] = s[5];
	s[5] = s[1];
	s[1] = t;
	// Row 2: right by 2
	s.swap(2, 10);
	s.swap(6, 14);
	// Row 3: right by 3 (left by 1)
	let t = s[3];
	s[3] = s[7];
	s[7] = s[11];
	s[11] = s[15];
	s[15] = t;
}

fn mix_columns(s: &mut [u8; 16]) {
	for col in 0..4 {
		let i = col * 4;
		let (s0, s1, s2, s3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
		s[i] = gf_mul(2, s0) ^ gf_mul(3, s1) ^ s2 ^ s3;
		s[i + 1] = s0 ^ gf_mul(2, s1) ^ gf_mul(3, s2) ^ s3;
		s[i + 2] = s0 ^ s1 ^ gf_mul(2, s2) ^ gf_mul(3, s3);
		s[i + 3] = gf_mul(3, s0) ^ s1 ^ s2 ^ gf_mul(2, s3);
	}
}

fn inv_mix_columns(s: &mut [u8; 16]) {
	for col in 0..4 {
		let i = col * 4;
		let (s0, s1, s2, s3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
		s[i] = gf_mul(0x0e, s0) ^ gf_mul(0x0b, s1) ^ gf_mul(0x0d, s2) ^ gf_mul(0x09, s3);
		s[i + 1] = gf_mul(0x09, s0) ^ gf_mul(0x0e, s1) ^ gf_mul(0x0b, s2) ^ gf_mul(0x0d, s3);
		s[i + 2] = gf_mul(0x0d, s0) ^ gf_mul(0x09, s1) ^ gf_mul(0x0e, s2) ^ gf_mul(0x0b, s3);
		s[i + 3] = gf_mul(0x0b, s0) ^ gf_mul(0x0d, s1) ^ gf_mul(0x09, s2) ^ gf_mul(0x0e, s3);
	}
}

/// AES-128-CBC encryption without padding (input length must be a multiple of
/// 16 bytes).
fn aes_128_cbc_encrypt_raw(key: &[u8], iv: &[u8], plaintext: &[u8]) -> Vec<u8> {
	let Some(aes) = AesKey::new(key) else {
		return Vec::new();
	};
	let mut prev = [0u8; 16];
	prev.copy_from_slice(&iv[..16]);

	let mut out = Vec::with_capacity(plaintext.len());
	for chunk in plaintext.as_chunks::<16>().0 {
		let mut block = [0u8; 16];
		for i in 0..16 {
			block[i] = chunk[i] ^ prev[i];
		}
		aes.encrypt_block(&mut block);
		out.extend_from_slice(&block);
		prev = block;
	}
	out
}

/// AES-CBC decryption without unpadding (used for `/UE`, `/OE`, and as building
/// block).
fn aes_cbc_decrypt_raw(key: &[u8], iv: &[u8], ciphertext: &[u8]) -> Vec<u8> {
	let Some(aes) = AesKey::new(key) else {
		return Vec::new();
	};
	let mut prev = [0u8; 16];
	prev.copy_from_slice(&iv[..16]);

	let blocks = ciphertext.len() / 16;
	let mut out = Vec::with_capacity(blocks * 16);
	for chunk in ciphertext[..blocks * 16].as_chunks::<16>().0 {
		let mut block = [0u8; 16];
		block.copy_from_slice(chunk);
		let next_prev = block;
		aes.decrypt_block(&mut block);
		for i in 0..16 {
			block[i] ^= prev[i];
		}
		out.extend_from_slice(&block);
		prev = next_prev;
	}
	out
}

/// Decrypts a PDF AES-CBC payload with a prepended 16-byte IV and PKCS#7
/// padding.
fn aes_cbc_decrypt_with_iv(key: &[u8], data: &[u8]) -> Vec<u8> {
	if data.len() < 32 {
		return Vec::new();
	}
	let iv = &data[..16];
	let ciphertext = &data[16..];
	let mut out = aes_cbc_decrypt_raw(key, iv, ciphertext);
	if let Some(&pad) = out.last() {
		let pad_len = usize::from(pad);
		if (1..=16).contains(&pad_len)
			&& pad_len <= out.len()
			&& out[out.len() - pad_len..].iter().all(|&b| b == pad)
		{
			out.truncate(out.len() - pad_len);
		}
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::object::Object;

	fn hex(bytes: &[u8]) -> String {
		use std::fmt::Write;
		let mut s = String::with_capacity(bytes.len() * 2);
		for b in bytes {
			let _ = write!(s, "{b:02x}");
		}
		s
	}

	#[test]
	fn md5_rfc1321_vectors() {
		assert_eq!(hex(&md5(b"")), "d41d8cd98f00b204e9800998ecf8427e");
		assert_eq!(hex(&md5(b"a")), "0cc175b9c0f1b6a831c399e269772661");
		assert_eq!(hex(&md5(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
		assert_eq!(hex(&md5(b"message digest")), "f96b697d7cb7938d525a2f31aaf161d0");
		assert_eq!(hex(&md5(b"abcdefghijklmnopqrstuvwxyz")), "c3fcd3d76192e4007dfb496cca67e13b");
	}

	#[test]
	fn rc4_standard_vector() {
		let ct = rc4(b"Key", b"Plaintext");
		assert_eq!(hex(&ct), "bbf316e8d940af0ad3");
		assert_eq!(rc4(b"Key", &ct), b"Plaintext");
	}

	#[test]
	fn aes_sbox_inverse_and_fips197_vectors() {
		for i in 0..256 {
			assert_eq!(AES_INV_SBOX[usize::from(AES_SBOX[i])], i as u8);
		}

		// FIPS 197 Appendix C.1 (AES-128).
		let key128 = [
			0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
			0x0f,
		];
		let pt = [
			0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
			0xff,
		];
		let expected128 = [
			0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4, 0xc5,
			0x5a,
		];
		let aes128 = AesKey::new(&key128).unwrap();
		let mut block = pt;
		aes128.encrypt_block(&mut block);
		assert_eq!(block, expected128);
		aes128.decrypt_block(&mut block);
		assert_eq!(block, pt);

		// FIPS 197 Appendix C.3 (AES-256).
		let key256: [u8; 32] = core::array::from_fn(|i| i as u8);
		let expected256 = [
			0x8e, 0xa2, 0xb7, 0xca, 0x51, 0x67, 0x45, 0xbf, 0xea, 0xfc, 0x49, 0x90, 0x4b, 0x49, 0x60,
			0x89,
		];
		let aes256 = AesKey::new(&key256).unwrap();
		let mut block = pt;
		aes256.encrypt_block(&mut block);
		assert_eq!(block, expected256);
		aes256.decrypt_block(&mut block);
		assert_eq!(block, pt);
	}

	#[test]
	fn aes_cbc_roundtrip_with_pkcs7() {
		let key = [0x42u8; 16];
		let iv = [0x11u8; 16];
		let mut padded = b"Hello PDF AES-128-CBC!".to_vec();
		let pad = 16 - (padded.len() % 16);
		padded.extend(std::iter::repeat_n(pad as u8, pad));

		let ct = aes_128_cbc_encrypt_raw(&key, &iv, &padded);
		let mut payload = iv.to_vec();
		payload.extend_from_slice(&ct);

		assert_eq!(aes_cbc_decrypt_with_iv(&key, &payload), b"Hello PDF AES-128-CBC!");
	}

	/// Builds the 128-bit file key and the `/O` and `/U` entries for user
	/// password `secret` and owner password `owner` at revision `r` (3 or 4).
	fn standard_entries(id0: &[u8], p: i32, r: i64) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
		let owner_pw = b"owner";
		let user_pw = b"secret";

		// Build /O (Algorithm 3).
		let mut owner_hash = md5(&pad_password(owner_pw));
		for _ in 0..50 {
			owner_hash = md5(&owner_hash);
		}
		let mut o_val = pad_password(user_pw).to_vec();
		for i in 0u8..20 {
			let step_key: Vec<u8> = owner_hash[..16].iter().map(|&b| b ^ i).collect();
			o_val = rc4(&step_key, &o_val);
		}

		// Build /U (Algorithm 5).
		let key = compute_key_r2_r4(user_pw, &o_val, p as u32, id0, r, 16, true);
		let mut u_in = PASSWORD_PADDING.to_vec();
		u_in.extend_from_slice(id0);
		let mut u_val = md5(&u_in).to_vec();
		for i in 0u8..20 {
			let step_key: Vec<u8> = key.iter().map(|&b| b ^ i).collect();
			u_val = rc4(&step_key, &u_val);
		}
		u_val.extend_from_slice(&[0u8; 16]);
		(key, o_val, u_val)
	}

	#[test]
	fn standard_security_handler_v2_r3_roundtrip() {
		let id0 = b"0123456789abcdef";
		let p: i32 = -4;
		let (key, o_val, u_val) = standard_entries(id0, p, 3);

		let mut dict = Dict::new();
		dict.insert("Filter", Object::Name("Standard".into()));
		dict.insert("V", Object::Int(2));
		dict.insert("R", Object::Int(3));
		dict.insert("Length", Object::Int(128));
		dict.insert("P", Object::Int(i64::from(p)));
		dict.insert("O", Object::String(o_val));
		dict.insert("U", Object::String(u_val));

		// Empty password should fail with PasswordRequired; wrong password with
		// InvalidPassword.
		assert!(matches!(
			SecurityHandler::from_encrypt_dict(&dict, id0, ""),
			Err(PdfError::PasswordRequired)
		));
		assert!(matches!(
			SecurityHandler::from_encrypt_dict(&dict, id0, "wrong"),
			Err(PdfError::InvalidPassword)
		));

		// Both user and owner passwords must authenticate and decrypt
		// identically.
		let h_user = SecurityHandler::from_encrypt_dict(&dict, id0, "secret").unwrap();
		let h_owner = SecurityHandler::from_encrypt_dict(&dict, id0, "owner").unwrap();
		assert!(h_user.is_encrypted());
		assert!(h_user.permissions().can_print());
		assert!(h_user.permissions().can_copy());

		let obj_ref = ObjRef::new(5, 0);
		let obj_key = derive_object_key(&key, obj_ref, false);
		let ciphertext = rc4(&obj_key, b"Confidential PDF String");
		assert_eq!(h_user.decrypt_string(obj_ref, &ciphertext), b"Confidential PDF String");
		assert_eq!(h_owner.decrypt_string(obj_ref, &ciphertext), b"Confidential PDF String");
	}

	#[test]
	fn v4_crypt_filter_length_is_capped_at_the_md5_digest() {
		let id0 = b"0123456789abcdef";
		let p: i32 = -4;
		let (key, o_val, u_val) = standard_entries(id0, p, 4);

		let obj_ref = ObjRef::new(5, 0);
		let iv = [0x11u8; 16];
		let mut padded = b"Confidential".to_vec();
		padded.extend([4; 4]);
		let mut payload = iv.to_vec();
		payload.extend(aes_128_cbc_encrypt_raw(
			&derive_object_key(&key, obj_ref, true),
			&iv,
			&padded,
		));

		// Byte lengths, then the same field written in bits.
		for length in [16, 17, 32, 39, 128, 136, 256, i64::MAX] {
			let mut filter = Dict::new();
			filter.insert("CFM", Object::Name("AESV2".into()));
			filter.insert("Length", Object::Int(length));
			let mut filters = Dict::new();
			filters.insert("StdCF", Object::Dict(filter));

			let mut dict = Dict::new();
			dict.insert("Filter", Object::Name("Standard".into()));
			dict.insert("V", Object::Int(4));
			dict.insert("R", Object::Int(4));
			dict.insert("P", Object::Int(i64::from(p)));
			dict.insert("O", Object::String(o_val.clone()));
			dict.insert("U", Object::String(u_val.clone()));
			dict.insert("CF", Object::Dict(filters));
			dict.insert("StmF", Object::Name("StdCF".into()));
			dict.insert("StrF", Object::Name("StdCF".into()));

			for password in ["secret", "owner"] {
				let handler = SecurityHandler::from_encrypt_dict(&dict, id0, password)
					.unwrap_or_else(|e| panic!("/Length {length}, password {password}: {e}"));
				assert_eq!(handler.decrypt_stream(obj_ref, &payload), b"Confidential");
			}
			assert!(matches!(
				SecurityHandler::from_encrypt_dict(&dict, id0, "wrong"),
				Err(PdfError::InvalidPassword)
			));
		}
	}
}
