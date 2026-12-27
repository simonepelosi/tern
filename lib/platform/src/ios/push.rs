//! Remote notifications: the device's APNs token, the keys the app's
//! extensions open pushed text with, and the background push that withdraws
//! a notification.
//!
//! [`register`] asks UIKit for the token; the app delegate answers with
//! [`token`]. Pushed text is sealed end to end and shown by the app's
//! Notification Service Extension (`tools/ios/extensions/notify`) while the
//! app is suspended, so [`set_keys`] leaves the keys where the extension
//! reads them: one generic-password keychain item whose access group is the
//! app group `group.<bundle id>`, service `<bundle id>.push-keys`, account
//! [`ACCOUNT`], readable after the first unlock (the extension runs while
//! the device is locked) and kept on this device only (in no backup, never
//! synchronized). Its value is the JSON
//! `{"v":1,"keys":[{"grant":"…","key":"…","host":"…"}]}`, each key as
//! base64url without padding; `tools/ios/extensions/shared/KeyStore.swift`
//! reads it.
//!
//! A push comes through a gateway and Apple, which may do no more than drop
//! it: what one says is used only for an id of its own grant, and a `clear`
//! withdraws a notification only when its sealed text proves it is the
//! host's and newer than what was shown (`clear`). For that the app reads
//! the ledger the extension keeps in the app group's defaults. The
//! preferences daemon hands out whole values, so a read beside the
//! extension's write sees the ledger before or after it, never half of it;
//! the app only reads. A read that comes just before the write of a newer
//! notification lets an old `clear` sent again at that instant withdraw it,
//! which is no more than the dropped notification its sender could have
//! caused anyway.

use std::{
	fs,
	ptr::{self, NonNull},
	sync::LazyLock,
};

use block2::{DynBlock, RcBlock};
use dispatch2::{DispatchQueue, MainThreadBound};
use objc2::{AnyThread, MainThreadMarker, msg_send, runtime::AnyObject};
use objc2_core_foundation::{CFBoolean, CFData, CFDictionary, CFRetained, CFString, CFType};
use objc2_foundation::{
	NSArray, NSData, NSDictionary, NSJSONSerialization, NSJSONWritingOptions, NSNumber, NSString,
	NSUserDefaults,
};
use objc2_security::{
	SecItemAdd, SecItemCopyMatching, SecItemDelete, SecItemUpdate, errSecItemNotFound,
	errSecSuccess, kSecAttrAccessGroup, kSecAttrAccessible,
	kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly, kSecAttrAccount, kSecAttrService, kSecClass,
	kSecClassGenericPassword, kSecMatchLimit, kSecMatchLimitOne, kSecReturnData, kSecValueData,
};
use objc2_user_notifications::{UNNotification, UNUserNotificationCenter};
use parking_lot::Mutex;
use stencil_encoding::{
	base64::{Engine as _, URL_SAFE_NO_PAD},
	hex,
};

use super::{clear::Pushed, main_bundle, uikit};
use crate::{PushKey, PushService, PushToken};

/// The account of the keychain item holding the keys.
const ACCOUNT: &str = "keys";
/// The key of the extension's ledger in the app group's defaults
/// (`SeqLedger.defaultsKey`).
const LEDGER: &str = "push-seq";
/// `UIBackgroundFetchResultNoData`: a background push left nothing to
/// download.
const NO_DATA: usize = 1;

/// A keychain query dictionary.
type Query = CFRetained<CFDictionary<CFString, CFType>>;

/// Whether this build's token belongs to APNs' development environment: the
/// simulator's does, a device's when the build's provisioning profile says
/// so. An App Store build carries no profile and is production's.
static SANDBOX: LazyLock<bool> = LazyLock::new(|| {
	if cfg!(target_abi = "sim") {
		return true;
	}
	let profile = main_bundle()
		.and_then(|bundle| {
			bundle.pathForResource_ofType(
				Some(&NSString::from_str("embedded")),
				Some(&NSString::from_str("mobileprovision")),
			)
		})
		.and_then(|path| fs::read(path.to_string()).ok());
	profile
		.as_deref()
		.and_then(aps_environment)
		.is_some_and(|environment| environment == b"development")
});

/// Asks UIKit to register with APNs; the app delegate gets the token or the
/// failure, now and whenever the token changes.
pub fn register() {
	// SAFETY: `registerForRemoteNotifications` takes and returns nothing.
	let _: () = unsafe { msg_send![&*uikit::application(), registerForRemoteNotifications] };
}

/// What the app learns of the device token UIKit registered.
pub fn token(token: &NSData) -> PushToken {
	PushToken {
		service: PushService::Apns { sandbox: *SANDBOX },
		token:   hex::encode(&token.to_vec()),
	}
}

/// The value of the `aps-environment` entitlement in a provisioning
/// profile: a CMS envelope around a property list in XML, read as text.
fn aps_environment(profile: &[u8]) -> Option<&[u8]> {
	const KEY: &[u8] = b"<key>aps-environment</key>";
	const CLOSE: &[u8] = b"</string>";
	let at = profile
		.windows(KEY.len())
		.position(|window| window == KEY)?;
	let value = profile[at + KEY.len()..]
		.trim_ascii_start()
		.strip_prefix(b"<string>")?;
	let end = value
		.windows(CLOSE.len())
		.position(|window| window == CLOSE)?;
	Some(&value[..end])
}

/// The query for the keychain item of the app `app` (its bundle
/// identifier), plus `extra` attributes.
fn item(app: &str, extra: &[(&CFString, &CFType)]) -> Query {
	let group = CFString::from_str(&format!("group.{app}"));
	let service = CFString::from_str(&format!("{app}.push-keys"));
	let account = CFString::from_str(ACCOUNT);
	// SAFETY: the Security framework's attribute keys and values are
	// immutable constants initialized when the framework loads.
	let (class, generic) = unsafe { (kSecClass, kSecClassGenericPassword) };
	// SAFETY: as above.
	let (group_key, service_key, account_key) =
		unsafe { (kSecAttrAccessGroup, kSecAttrService, kSecAttrAccount) };
	let mut keys: Vec<&CFString> = vec![class, group_key, service_key, account_key];
	let mut values: Vec<&CFType> = vec![generic, &group, &service, &account];
	for &(key, value) in extra {
		keys.push(key);
		values.push(value);
	}
	CFDictionary::from_slices(&keys, &values)
}

/// Replaces the stored keys with `keys` (none deletes the item). A failure
/// is logged: pushes then show the gateway's fallback text.
pub fn set_keys(keys: &[PushKey]) {
	let Some(app) = main_bundle().and_then(|bundle| bundle.bundleIdentifier()) else {
		return;
	};
	let app = app.to_string();
	let status = if keys.is_empty() {
		// SAFETY: the query is a valid dictionary.
		let status = unsafe { SecItemDelete(item(&app, &[]).as_ref()) };
		if status == errSecItemNotFound {
			errSecSuccess
		} else {
			status
		}
	} else {
		let Some(value) = encode(keys) else {
			return;
		};
		store(&app, &value)
	};
	if status == errSecSuccess {
		tracing::debug!(count = keys.len(), "push keys stored");
	} else {
		tracing::warn!(status, "cannot store the push keys");
	}
}

/// Makes `value` the value of the app `app`'s keychain item, creating the
/// item when there is none; the Security framework's status.
fn store(app: &str, value: &[u8]) -> i32 {
	let value = CFData::from_bytes(value);
	// SAFETY: immutable framework constants (see `item`).
	let (value_key, accessible_key, this_device_after_first_unlock) = unsafe {
		(kSecValueData, kSecAttrAccessible, kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly)
	};
	let fresh: [(&CFString, &CFType); 2] =
		[(value_key, &value), (accessible_key, this_device_after_first_unlock)];
	let (keys, values): (Vec<_>, Vec<_>) = fresh.iter().copied().unzip();
	let update = CFDictionary::<CFString, CFType>::from_slices(&keys, &values);
	// SAFETY: both dictionaries are valid for the call.
	let status = unsafe { SecItemUpdate(item(app, &[]).as_ref(), update.as_ref()) };
	if status != errSecItemNotFound {
		return status;
	}
	// SAFETY: the attributes are a valid dictionary; a null `result` asks
	// for nothing back.
	unsafe { SecItemAdd(item(app, &fresh).as_ref(), ptr::null_mut()) }
}

/// The value of the app `app`'s keychain item: `None` when there is none or
/// it cannot be read (before the first unlock after a restart).
fn stored_keys(app: &str) -> Option<Vec<u8>> {
	// SAFETY: immutable framework constants (see `item`).
	let (return_data, limit, one) = unsafe { (kSecReturnData, kSecMatchLimit, kSecMatchLimitOne) };
	let query = item(app, &[(return_data, CFBoolean::new(true)), (limit, one)]);
	let mut result: *const CFType = ptr::null();
	// SAFETY: `query` is a valid dictionary and `result` a valid out
	// pointer; on success it holds a +1 reference taken over below.
	let status = unsafe { SecItemCopyMatching(query.as_ref(), &mut result) };
	if status != errSecSuccess {
		return None;
	}
	let result = NonNull::new(result.cast_mut())?;
	// SAFETY: `SecItemCopyMatching` returned the result retained (the
	// Create rule); `CFRetained` releases it.
	let result = unsafe { CFRetained::from_raw(result) };
	result.downcast::<CFData>().ok().map(|data| data.to_vec())
}

/// The ledger the extension of the app `app` stored: `None` while it has
/// shown nothing.
fn stored_ledger(app: &str) -> Option<Vec<u8>> {
	let group = NSString::from_str(&format!("group.{app}"));
	let defaults = NSUserDefaults::initWithSuiteName(NSUserDefaults::alloc(), Some(&group))?;
	let ledger = defaults.dataForKey(&NSString::from_str(LEDGER))?;
	Some(ledger.to_vec())
}

/// Whether `pushed` is a `clear` to act on: its host's, and newer than
/// what the extension showed for its id (see [`Pushed::withdraws`]).
fn withdraws(pushed: &Pushed) -> bool {
	let Some(app) = main_bundle().and_then(|bundle| bundle.bundleIdentifier()) else {
		return false;
	};
	let app = app.to_string();
	stored_keys(&app).is_some_and(|keys| pushed.withdraws(&keys, stored_ledger(&app).as_deref()))
}

/// The keychain item's value for `keys`.
fn encode(keys: &[PushKey]) -> Option<Vec<u8>> {
	let text = NSString::from_str;
	let (grant, key, host) = (text("grant"), text("key"), text("host"));
	let entries: Vec<_> = keys
		.iter()
		.map(|entry| {
			NSDictionary::from_slices(&[&*grant, &*key, &*host], &[
				&*text(&entry.grant),
				&*text(&URL_SAFE_NO_PAD.encode(entry.key)),
				&*text(&entry.host),
			])
		})
		.collect();
	let entries = NSArray::from_retained_slice(&entries);
	let version = NSNumber::new_i32(1);
	let values: [&AnyObject; 2] = [&version, &entries];
	let root = NSDictionary::from_slices(&[&*text("v"), &*text("keys")], &values);
	let root: &AnyObject = &root;
	// SAFETY: `root` is a dictionary with string keys holding a number and
	// an array of dictionaries of strings, all of which JSON can express.
	let encoded = unsafe {
		NSJSONSerialization::dataWithJSONObject_options_error(root, NSJSONWritingOptions::empty())
	};
	match encoded {
		Ok(data) => Some(data.to_vec()),
		Err(error) => {
			tracing::warn!(error = %error.localizedDescription(), "cannot encode the push keys");
			None
		},
	}
}

/// Handles a background push (`content-available`): a `kind: clear` that
/// is its host's and newer than what was shown ([`withdraws`]) withdraws
/// the delivered notifications it names, those whose identifier (the APNs
/// collapse id) or whose own payload carries its `id`. Calls
/// `done` (UIKit's fetch completion handler, after which the app is
/// suspended again) once the notification center has taken the removal:
/// the center removes asynchronously and answers requests in order, so its
/// answer to a later query follows the removal.
pub fn received(mtm: MainThreadMarker, info: &NSDictionary, done: &DynBlock<dyn Fn(usize)>) {
	let Some(id) = envelope(info).filter(withdraws).map(|pushed| pushed.id) else {
		tracing::debug!("push withdraws nothing");
		done.call((NO_DATA,));
		return;
	};
	tracing::debug!("push withdraws a notification");
	let name = NSString::from_str(&id);
	let done = Mutex::new(Some(MainThreadBound::new(done.copy(), mtm)));
	let listed = RcBlock::new(move |delivered: NonNull<NSArray<UNNotification>>| {
		let Some(done) = done.lock().take() else {
			return;
		};
		// SAFETY: the center passes a valid array, alive for this call.
		let delivered = unsafe { delivered.as_ref() };
		let withdrawn: Vec<_> = delivered
			.iter()
			.filter_map(|notification| {
				let request = notification.request();
				let identifier = request.identifier();
				let named = identifier == name
					|| envelope(&request.content().userInfo()).is_some_and(|shown| shown.id == id);
				named.then_some(identifier)
			})
			.collect();
		let center = UNUserNotificationCenter::currentNotificationCenter();
		center.removeDeliveredNotificationsWithIdentifiers(&NSArray::from_retained_slice(&withdrawn));
		let done = Mutex::new(Some(done));
		let removed = RcBlock::new(move |_: NonNull<NSArray<UNNotification>>| {
			let Some(done) = done.lock().take() else {
				return;
			};
			DispatchQueue::main().exec_async(move || {
				if let Some(mtm) = MainThreadMarker::new() {
					done.into_inner(mtm).call((NO_DATA,));
				}
			});
		});
		center.getDeliveredNotificationsWithCompletionHandler(&removed);
	});
	UNUserNotificationCenter::currentNotificationCenter()
		.getDeliveredNotificationsWithCompletionHandler(&listed);
}

/// The id its sender gave the pushed notification whose payload is `info`,
/// `None` for a notification that was not pushed by a Tern host. APNs
/// delivers a push under that id (its collapse id), but the payload says it
/// either way.
pub fn pushed_id(info: &NSDictionary) -> Option<String> {
	envelope(info).map(|pushed| pushed.id)
}

/// The grants whose hosts the app shows itself ([`watch`]); the
/// notification center asks on a thread of its own.
static WATCHED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Replaces the grants whose hosts the app in front shows itself.
pub fn watch(grants: &[String]) {
	grants.clone_into(&mut WATCHED.lock());
}

/// Whether the app shows what the pushed notification with payload `info`
/// says by itself; false for a notification without a known grant.
pub fn watched(info: &NSDictionary) -> bool {
	envelope(info).is_some_and(|pushed| WATCHED.lock().contains(&pushed.grant))
}

/// A pushed payload's `tern` dictionary, when it is version 1 and about an
/// id of its own grant: any other payload is ignored.
fn envelope(info: &NSDictionary) -> Option<Pushed> {
	let field = |dictionary: &NSDictionary, name: &str| {
		let name = NSString::from_str(name);
		let name: &AnyObject = &name;
		dictionary.objectForKey(name)
	};
	let tern = field(info, "tern")?;
	let tern = tern.downcast_ref::<NSDictionary>()?;
	if field(tern, "v")?.downcast_ref::<NSNumber>()?.as_i64() != 1 {
		return None;
	}
	let text = |name: &str| Some(field(tern, name)?.downcast_ref::<NSString>()?.to_string());
	let pushed = Pushed {
		grant:  text("grant")?,
		id:     text("id")?,
		kind:   text("kind")?,
		sealed: text("sealed")?,
	};
	pushed.owned().then_some(pushed)
}
