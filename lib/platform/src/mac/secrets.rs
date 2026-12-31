//! Secure storage in the login keychain: generic passwords
//! (`kSecClassGenericPassword`) keyed by service + account, readable after
//! the first unlock, through the Security framework's `SecItem` calls.
//!
//! [`encrypt`] seals with AES-256-GCM under a random 32-byte key kept as the
//! secret of account [`KEY_ACCOUNT`] under the service (created by the
//! first [`encrypt`], cached for the process). The envelope is
//! [`VERSION`], a random 12-byte nonce, then the ciphertext and its 16-byte
//! tag; the version byte is authenticated as associated data.

use std::{
	collections::HashMap,
	ffi::c_void,
	ptr::{self, NonNull},
	sync::LazyLock,
};

use aes_gcm::{
	Aes256Gcm, KeyInit,
	aead::{AeadInOut, inout::InOutBuf},
};
#[cfg(target_os = "macos")]
use objc2_core_foundation::CFNumber;
use objc2_core_foundation::{CFBoolean, CFData, CFDictionary, CFRetained, CFString, CFType};
#[cfg(target_os = "macos")]
use objc2_security::{
	SecCSFlags, SecCode, SecCodeSignatureFlags, SecStaticCode, kSecCodeInfoFlags,
};
use objc2_security::{
	SecCopyErrorMessageString, SecItemAdd, SecItemCopyMatching, SecItemDelete, SecItemUpdate,
	SecRandomCopyBytes, errSecAuthFailed, errSecDuplicateItem, errSecInteractionNotAllowed,
	errSecItemNotFound, errSecSuccess, errSecUserCanceled, kSecAttrAccessible,
	kSecAttrAccessibleAfterFirstUnlock, kSecAttrAccount, kSecAttrService, kSecClass,
	kSecClassGenericPassword, kSecMatchLimit, kSecMatchLimitOne, kSecRandomDefault, kSecReturnData,
	kSecValueData,
};
use parking_lot::Mutex;

use crate::HostError;

/// The account under each service holding its [`encrypt`] key.
const KEY_ACCOUNT: &str = "safe-storage";
/// The first byte of every envelope [`encrypt`] produces.
const VERSION: u8 = 1;
/// AES-GCM nonce length.
const NONCE_LEN: usize = 12;
/// AES-GCM tag length.
const TAG_LEN: usize = 16;
/// Envelope bytes around the ciphertext: version, nonce and tag.
const OVERHEAD: usize = 1 + NONCE_LEN + TAG_LEN;
/// An AES-256 key.
type Key = [u8; 32];

/// Keys of the services [`encrypt`] or [`decrypt`] used, so the keychain
/// (and any prompt it shows) is consulted once per service and process.
/// Held across the lookup, so concurrent first uses create one key.
static KEYS: LazyLock<Mutex<HashMap<String, Key>>> = LazyLock::new(Mutex::default);

/// A Security framework result code (`OSStatus`).
type OSStatus = i32;
/// `errSecSuccess`.
const SUCCESS: OSStatus = errSecSuccess;
/// `errSecItemNotFound`: no item matches.
const NOT_FOUND: OSStatus = errSecItemNotFound;
/// `errSecDuplicateItem`: the item exists.
const DUPLICATE: OSStatus = errSecDuplicateItem;
/// `errSecUserCanceled`: the user canceled the keychain's prompt.
const CANCELED: OSStatus = errSecUserCanceled;
/// `errSecAuthFailed`: the password typed into the keychain's prompt was
/// wrong.
const AUTH_FAILED: OSStatus = errSecAuthFailed;
/// `errSecInteractionNotAllowed`: the keychain is locked and may not prompt.
const NO_PROMPT: OSStatus = errSecInteractionNotAllowed;

/// A keychain query dictionary.
type Query = CFRetained<CFDictionary<CFString, CFType>>;

/// The query for `service` + `account` plus `extra` attributes.
fn query(service: &str, account: &str, extra: &[(&CFString, &CFType)]) -> Query {
	let service = CFString::from_str(service);
	let account = CFString::from_str(account);
	// SAFETY: the Security framework's attribute keys and values are
	// immutable constants initialized when the framework loads.
	let (class, generic, service_key, account_key) =
		unsafe { (kSecClass, kSecClassGenericPassword, kSecAttrService, kSecAttrAccount) };
	let mut keys: Vec<&CFString> = vec![class, service_key, account_key];
	let mut values: Vec<&CFType> = vec![generic, &service, &account];
	for &(key, value) in extra {
		keys.push(key);
		values.push(value);
	}
	CFDictionary::from_slices(&keys, &values)
}

/// `status` as an error, with the Security framework's message for it.
fn failure(status: OSStatus) -> HostError {
	HostError::Failed(message(status))
}

/// The Security framework's message for failed `status`.
fn message(status: OSStatus) -> String {
	tracing::warn!(status, "keychain operation failed");
	// SAFETY: `reserved` must be null; the function accepts any status.
	let message = unsafe { SecCopyErrorMessageString(status, ptr::null_mut()) };
	message.map_or_else(|| format!("keychain error {status}"), |message| message.to_string())
}

/// Adds the item for `service` + `account` holding `secret`.
fn add(service: &str, account: &str, secret: &[u8]) -> OSStatus {
	let data = CFData::from_bytes(secret);
	// SAFETY: immutable framework constants (see `query`).
	let (value_key, accessible_key, after_first_unlock) =
		unsafe { (kSecValueData, kSecAttrAccessible, kSecAttrAccessibleAfterFirstUnlock) };
	let attributes =
		query(service, account, &[(value_key, &data), (accessible_key, after_first_unlock)]);
	// SAFETY: `attributes` is a valid dictionary; a null `result` asks for
	// nothing back.
	unsafe { SecItemAdd(attributes.as_ref(), ptr::null_mut()) }
}

/// The secret stored for `service` + `account`, `None` when there is none.
pub fn get(service: &str, account: &str) -> Result<Option<Vec<u8>>, HostError> {
	// SAFETY: immutable framework constants (see `query`).
	let (return_data, limit, one) = unsafe { (kSecReturnData, kSecMatchLimit, kSecMatchLimitOne) };
	let query = query(service, account, &[(return_data, CFBoolean::new(true)), (limit, one)]);
	let mut result: *const CFType = ptr::null();
	// SAFETY: `query` is a valid dictionary and `result` a valid out
	// pointer; on success it holds a +1 reference we take over below.
	let status = unsafe { SecItemCopyMatching(query.as_ref(), &mut result) };
	match status {
		SUCCESS => {
			let Some(result) = NonNull::new(result.cast_mut()) else {
				return Ok(Some(Vec::new()));
			};
			// SAFETY: `SecItemCopyMatching` returned the result retained
			// (the Create rule); `CFRetained` releases it.
			let result = unsafe { CFRetained::from_raw(result) };
			result
				.downcast::<CFData>()
				.map(|data| Some(data.to_vec()))
				.map_err(|_| HostError::Failed(stencil_i18n::tr!("secret_error.no_data").into_owned()))
		},
		NOT_FOUND => Ok(None),
		// The keychain would not hand it over: the user canceled or failed its
		// unlock or access prompt, or it is locked with no prompt allowed.
		CANCELED | AUTH_FAILED | NO_PROMPT => Err(HostError::Locked(message(status))),
		status => Err(failure(status)),
	}
}

/// Stores `secret` for `service` + `account`, replacing any.
pub fn set(service: &str, account: &str, secret: &[u8]) -> Result<(), HostError> {
	let data = CFData::from_bytes(secret);
	// SAFETY: immutable framework constant (see `query`).
	let value_key = unsafe { kSecValueData };
	let update = CFDictionary::<CFString, CFType>::from_slices(&[value_key], &[&data]);
	let existing = query(service, account, &[]);
	// Update first, add when missing; an add racing another writer
	// becomes an update.
	for _ in 0..2 {
		// SAFETY: both dictionaries are valid for the call.
		match unsafe { SecItemUpdate(existing.as_ref(), update.as_ref()) } {
			SUCCESS => return Ok(()),
			NOT_FOUND => {},
			status => return Err(failure(status)),
		}
		match add(service, account, secret) {
			SUCCESS => return Ok(()),
			DUPLICATE => {},
			status => return Err(failure(status)),
		}
	}
	Err(failure(DUPLICATE))
}

/// Deletes the secret for `service` + `account`; whether there was one.
pub fn delete(service: &str, account: &str) -> Result<bool, HostError> {
	let query = query(service, account, &[]);
	// SAFETY: `query` is a valid dictionary.
	match unsafe { SecItemDelete(query.as_ref()) } {
		SUCCESS => Ok(true),
		NOT_FOUND => Ok(false),
		status => Err(failure(status)),
	}
}

/// Whether this executable's signature names a signer (signed, and not ad
/// hoc), so the keychain recognizes its rebuilds; read once per process.
/// See [`crate::secrets::stable_identity`].
#[cfg(target_os = "macos")]
pub fn stable_identity() -> bool {
	static STABLE: LazyLock<bool> = LazyLock::new(|| {
		signature_flags().is_some_and(|flags| !flags.contains(SecCodeSignatureFlags::Adhoc))
	});
	*STABLE
}

/// This executable's code signature flags, `None` when it is unsigned.
#[cfg(target_os = "macos")]
fn signature_flags() -> Option<SecCodeSignatureFlags> {
	let mut code: *mut SecCode = ptr::null_mut();
	// SAFETY: `code` is a valid out pointer; on success it holds a +1
	// reference taken over below.
	if unsafe { SecCode::copy_self(SecCSFlags::DefaultFlags, NonNull::from(&mut code)) } != SUCCESS {
		return None;
	}
	// SAFETY: returned retained (the Copy rule); `CFRetained` releases it.
	let code = unsafe { CFRetained::from_raw(NonNull::new(code)?) };
	let mut on_disk: *const SecStaticCode = ptr::null();
	// SAFETY: as above.
	if unsafe { code.copy_static_code(SecCSFlags::DefaultFlags, NonNull::from(&mut on_disk)) }
		!= SUCCESS
	{
		return None;
	}
	// SAFETY: returned retained (the Copy rule).
	let on_disk = unsafe { CFRetained::from_raw(NonNull::new(on_disk.cast_mut())?) };
	let mut info: *const CFDictionary = ptr::null();
	// SAFETY: as above. `kSecCodeInfoFlags` is a generic key returned by
	// `DefaultFlags` without parsing the CMS signature or certificate chain.
	let status = unsafe {
		SecCode::copy_signing_information(
			&on_disk,
			SecCSFlags::DefaultFlags,
			NonNull::from(&mut info),
		)
	};
	if status != SUCCESS {
		return None;
	}
	// SAFETY: returned retained (the Copy rule); the signing information
	// dictionary maps `CFString` keys to CF values.
	let info = unsafe {
		CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(CFRetained::from_raw(
			NonNull::new(info.cast_mut())?,
		))
	};
	// SAFETY: immutable framework constant (see `query`).
	let flags = info.get(unsafe { kSecCodeInfoFlags })?;
	let flags = flags.downcast::<CFNumber>().ok()?.as_i64()?;
	Some(SecCodeSignatureFlags(u32::try_from(flags).ok()?))
}

/// Fills `bytes` from the system's cryptographic random generator.
fn random(bytes: &mut [u8]) -> Result<(), HostError> {
	let Some(buffer) = NonNull::new(bytes.as_mut_ptr().cast::<c_void>()) else {
		return Ok(());
	};
	// SAFETY: `buffer` points to `bytes.len()` writable bytes;
	// `kSecRandomDefault` is the documented generator.
	let status = unsafe { SecRandomCopyBytes(kSecRandomDefault, bytes.len(), buffer) };
	if status == SUCCESS {
		Ok(())
	} else {
		Err(failure(status))
	}
}

/// `service`'s [`encrypt`] key, created when missing and `create`; `None`
/// when missing and not `create`.
fn key(service: &str, create: bool) -> Result<Option<Key>, HostError> {
	let mut keys = KEYS.lock();
	if let Some(key) = keys.get(service) {
		return Ok(Some(*key));
	}
	let parse = |stored: Option<Vec<u8>>| {
		stored
			.and_then(|stored| Key::try_from(stored.as_slice()).ok())
			.ok_or_else(|| {
				HostError::Failed(stencil_i18n::tr!(
					"secret_error.corrupt_key",
					account = KEY_ACCOUNT,
					service = service
				))
			})
	};
	let key = match get(service, KEY_ACCOUNT)? {
		Some(stored) => parse(Some(stored))?,
		None if create => {
			let mut key = Key::default();
			random(&mut key)?;
			match add(service, KEY_ACCOUNT, &key) {
				SUCCESS => key,
				// Another process created it first: use theirs.
				DUPLICATE => parse(get(service, KEY_ACCOUNT)?)?,
				status => return Err(failure(status)),
			}
		},
		None => return Ok(None),
	};
	keys.insert(service.to_owned(), key);
	Ok(Some(key))
}

/// The envelope of `plain` sealed with `key` and `nonce`.
fn seal(key: &Key, nonce: [u8; NONCE_LEN], plain: &[u8]) -> Result<Vec<u8>, HostError> {
	let mut sealed = Vec::with_capacity(OVERHEAD + plain.len());
	sealed.push(VERSION);
	sealed.extend_from_slice(&nonce);
	sealed.extend_from_slice(plain);
	let tag = Aes256Gcm::new(key.into())
		.encrypt_inout_detached(&nonce.into(), &[VERSION], (&mut sealed[1 + NONCE_LEN..]).into())
		.map_err(|_| {
			HostError::Failed(stencil_i18n::tr!("secret_error.message_too_long").into_owned())
		})?;
	sealed.extend_from_slice(&tag);
	Ok(sealed)
}

/// The plaintext of the envelope `sealed` under `key`.
fn open(key: &Key, sealed: &[u8]) -> Result<Vec<u8>, HostError> {
	let foreign = || HostError::Failed(stencil_i18n::tr!("secret_error.foreign").into_owned());
	if sealed.len() < OVERHEAD || sealed[0] != VERSION {
		return Err(foreign());
	}
	let (&nonce, rest) = sealed[1..]
		.split_first_chunk::<NONCE_LEN>()
		.ok_or_else(foreign)?;
	let (body, &tag) = rest.split_last_chunk::<TAG_LEN>().ok_or_else(foreign)?;
	let mut plain = vec![0; body.len()];
	let buffer = InOutBuf::new(body, &mut plain).map_err(|_| foreign())?;
	Aes256Gcm::new(key.into())
		.decrypt_inout_detached(&nonce.into(), &[VERSION], buffer, &tag.into())
		.map_err(|_| foreign())?;
	Ok(plain)
}

/// Encrypts `plain` with `service`'s key (created on first use).
pub fn encrypt(service: &str, plain: &[u8]) -> Result<Vec<u8>, HostError> {
	let key = key(service, true)?.ok_or_else(|| {
		HostError::Failed(stencil_i18n::tr!("secret_error.no_key", account = KEY_ACCOUNT))
	})?;
	let mut nonce = [0; NONCE_LEN];
	random(&mut nonce)?;
	seal(&key, nonce, plain)
}

/// Decrypts what [`encrypt`] returned for `service`.
pub fn decrypt(service: &str, cipher: &[u8]) -> Result<Vec<u8>, HostError> {
	if cipher.len() < OVERHEAD || cipher[0] != VERSION {
		return Err(HostError::Failed(stencil_i18n::tr!("secret_error.foreign").into_owned()));
	}
	let key = key(service, false)?
		.ok_or_else(|| HostError::Failed(stencil_i18n::tr!("secret_error.foreign").into_owned()))?;
	open(&key, cipher)
}

#[cfg(test)]
mod tests {
	use super::*;

	const KEY: Key = [7; 32];
	const NONCE: [u8; NONCE_LEN] = [9; NONCE_LEN];

	#[test]
	fn sealed_envelope_opens_with_its_key() {
		let sealed = seal(&KEY, NONCE, b"hunter2").unwrap();
		assert_eq!(sealed.len(), OVERHEAD + 7);
		assert_eq!(sealed[0], VERSION);
		assert_eq!(sealed[1..=NONCE_LEN], NONCE);
		assert_ne!(&sealed[1 + NONCE_LEN..][..7], b"hunter2", "the body is encrypted");
		assert_eq!(open(&KEY, &sealed).unwrap(), b"hunter2");
		assert_eq!(open(&KEY, &seal(&KEY, NONCE, b"").unwrap()).unwrap(), b"");
	}

	#[test]
	fn foreign_envelopes_are_rejected() {
		let sealed = seal(&KEY, NONCE, b"hunter2").unwrap();
		let rejected = |cipher: &[u8], key: &Key| {
			assert_eq!(open(key, cipher), Err(HostError::Failed("not encrypted by this app".into())));
		};
		rejected(&sealed, &[8; 32]);
		rejected(&sealed[..OVERHEAD - 1], &KEY);
		rejected(&[], &KEY);
		for index in [0, 1, 1 + NONCE_LEN, sealed.len() - 1] {
			let mut tampered = sealed.clone();
			tampered[index] ^= 1;
			rejected(&tampered, &KEY);
		}
		let mut other_version = sealed;
		other_version[0] = 2;
		rejected(&other_version, &KEY);
	}
}
