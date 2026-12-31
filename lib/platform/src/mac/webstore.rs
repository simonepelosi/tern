//! Website data stores and their cookies ([`WebStore`]): pages of the
//! default store keep their data in `WebKit`'s default `WKWebsiteDataStore`;
//! each profile name keeps its cookies and storage in a persistent store of
//! its own (`dataStoreForIdentifier:`, macOS 14 and later, with a stable id
//! derived from the name), or in a non-persistent store shared by its views
//! for the process's life on older systems; a private page gets a fresh
//! non-persistent store of its own. [`erase`] empties a store
//! (`removeDataOfTypes:modifiedSince:completionHandler:`).
//!
//! A page loads through a [`WebProxy`] (macOS 14 and later, [`proxies`]) by
//! its store's `proxyConfigurations`, which name the proxy: an HTTP
//! `CONNECT` or SOCKS5 proxy with its credentials (Network's
//! `nw_proxy_config_t`, looked up at run time). With a proxy of a realm that
//! is a store of the realm beside the page's own (the default store's, a
//! profile's; a private page's is still its own); with one of no realm, its
//! own, until a page of it is made without a proxy.

use std::{
	cell::RefCell,
	collections::HashMap,
	ffi::{CString, c_char, c_void},
	sync::OnceLock,
};

use block2::RcBlock;
#[cfg(feature = "webview-drive")]
use objc2::Message;
use objc2::{
	AnyThread, ClassType, MainThreadMarker, msg_send, rc::Retained, runtime::AnyObject, sel,
};
use objc2_foundation::{NSArray, NSDate, NSString, NSUUID};
#[cfg(feature = "webview-drive")]
use objc2_foundation::{
	NSDictionary, NSHTTPCookie, NSHTTPCookieDomain, NSHTTPCookieExpires, NSHTTPCookieName,
	NSHTTPCookiePath, NSHTTPCookiePropertyKey, NSHTTPCookieSameSiteLax, NSHTTPCookieSameSitePolicy,
	NSHTTPCookieSameSiteStrict, NSHTTPCookieSecure, NSHTTPCookieValue,
};
#[cfg(feature = "webview-drive")]
use objc2_web_kit::WKHTTPCookieStore;
use objc2_web_kit::WKWebsiteDataStore;
use stencil_encoding::hex;

#[cfg(feature = "webview-drive")]
use super::webview::Target;
#[cfg(feature = "webview-drive")]
use crate::{WebAnswer, WebCookie, WebViewEvent};
use crate::{WebProxy, WebProxyProtocol, WebStore, webengine::Routes};

thread_local! {
	/// The proxies the shared stores load through, by [`for_view`]'s name of
	/// each.
	static ROUTES: Routes = Routes::default();
	/// The stores handed out, by profile name.
	static STORES: RefCell<HashMap<String, Retained<WKWebsiteDataStore>>> = RefCell::new(HashMap::new());
}

/// What separates a proxied store's name from its proxy's realm.
const REALM: char = '\u{1f}';

/// The website data store a new view keeping its data in `store` uses: the
/// one its pages share ([`shared`]), or for a private page a fresh
/// non-persistent one of its own; through `proxy` (where [`proxies`]), that
/// one, or the store of the proxy's realm beside it, routed through it.
pub fn for_view(
	store: WebStore<'_>,
	proxy: Option<WebProxy<'_>>,
	mtm: MainThreadMarker,
) -> Retained<WKWebsiteDataStore> {
	let private = || {
		// SAFETY: a plain class constructor on the main thread.
		unsafe { WKWebsiteDataStore::nonPersistentDataStore(mtm) }
	};
	let Some(network) = network().filter(|_| proxies()) else {
		if proxy.is_some() {
			tracing::debug!("this macOS cannot proxy a web view; its page loads directly");
		}
		return shared(store, mtm).unwrap_or_else(private);
	};
	let realm = proxy.and_then(|proxy| proxy.realm);
	let name = match (store, realm) {
		(WebStore::Private, _) => {
			let data = private();
			if let Some(proxy) = proxy {
				route(&data, network, proxy);
			}
			return data;
		},
		(WebStore::Default, None) => String::new(),
		(WebStore::Default, Some(realm)) => format!("{REALM}{realm}"),
		(WebStore::Named(name), None) => name.to_owned(),
		(WebStore::Named(name), Some(realm)) => format!("{name}{REALM}{realm}"),
	};
	let data = if realm.is_some() {
		self::store(&name, mtm)
	} else {
		shared(store, mtm).unwrap_or_else(private)
	};
	// Only when it changes: the store's other pages may lose their
	// connections to it.
	if ROUTES.with(|routes| routes.change(&name, proxy)) {
		match proxy {
			Some(proxy) => route(&data, network, proxy),
			None => unroute(&data),
		}
	}
	data
}

/// Every store of this run keeping data for `store`: its own ([`shared`])
/// and those of the proxies its pages loaded through ([`for_view`]); none
/// for a private one.
pub fn family(store: WebStore<'_>, mtm: MainThreadMarker) -> Vec<Retained<WKWebsiteDataStore>> {
	let prefix = match store {
		WebStore::Default => String::from(REALM),
		WebStore::Named(name) => format!("{name}{REALM}"),
		WebStore::Private => return Vec::new(),
	};
	let proxied: Vec<_> = STORES.with_borrow(|stores| {
		stores
			.iter()
			.filter(|(name, _)| name.starts_with(&prefix))
			.map(|(_, data)| data.clone())
			.collect()
	});
	shared(store, mtm).into_iter().chain(proxied).collect()
}

/// Network's proxy configuration functions (macOS 14 and later).
#[derive(Clone, Copy)]
struct Network {
	/// `nw_endpoint_create_host`.
	endpoint: unsafe extern "C" fn(*const c_char, *const c_char) -> *mut c_void,
	/// `nw_proxy_config_create_http_connect`.
	connect:  unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void,
	/// `nw_proxy_config_create_socksv5`.
	socks5:   unsafe extern "C" fn(*mut c_void) -> *mut c_void,
	/// `nw_proxy_config_set_username_and_password`.
	login:    unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char),
	/// `nw_proxy_config_add_excluded_domain`.
	exclude:  unsafe extern "C" fn(*mut c_void, *const c_char),
}

/// [`Network`], when this macOS has it.
fn network() -> Option<Network> {
	static NETWORK: OnceLock<Option<Network>> = OnceLock::new();
	*NETWORK.get_or_init(|| {
		// SAFETY: a NUL-terminated framework path; the handle is never
		// closed, so the symbols stay valid for the process's life.
		let handle = unsafe {
			libc::dlopen(
				c"/System/Library/Frameworks/Network.framework/Network".as_ptr(),
				libc::RTLD_LAZY | libc::RTLD_LOCAL,
			)
		};
		if handle.is_null() {
			return None;
		}
		let symbol = |name: &std::ffi::CStr| {
			// SAFETY: a live handle and a NUL-terminated name.
			let found = unsafe { libc::dlsym(handle, name.as_ptr()) };
			(!found.is_null()).then_some(found)
		};
		let (endpoint, connect, socks5, login, exclude) = (
			symbol(c"nw_endpoint_create_host")?,
			symbol(c"nw_proxy_config_create_http_connect")?,
			symbol(c"nw_proxy_config_create_socksv5")?,
			symbol(c"nw_proxy_config_set_username_and_password")?,
			symbol(c"nw_proxy_config_add_excluded_domain")?,
		);
		// SAFETY: each symbol is Network's function of the signature its
		// field declares.
		unsafe {
			Some(Network {
				endpoint: std::mem::transmute::<
					*mut c_void,
					unsafe extern "C" fn(*const c_char, *const c_char) -> *mut c_void,
				>(endpoint),
				connect:  std::mem::transmute::<
					*mut c_void,
					unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void,
				>(connect),
				socks5:   std::mem::transmute::<
					*mut c_void,
					unsafe extern "C" fn(*mut c_void) -> *mut c_void,
				>(socks5),
				login:    std::mem::transmute::<
					*mut c_void,
					unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char),
				>(login),
				exclude:  std::mem::transmute::<
					*mut c_void,
					unsafe extern "C" fn(*mut c_void, *const c_char),
				>(exclude),
			})
		}
	})
}

/// Whether this macOS loads pages through a [`WebProxy`]: it has
/// [`Network`]'s proxy configurations and `WKWebsiteDataStore` takes them
/// (macOS 14 and later).
pub fn proxies() -> bool {
	network().is_some() && WKWebsiteDataStore::class().responds_to(sel!(setProxyConfigurations:))
}

/// Sends `data`'s connections the system's way again after a proxy
/// ([`route`]).
fn unroute(data: &WKWebsiteDataStore) {
	// SAFETY: `setProxyConfigurations:` exists (`proxies`, which `for_view`
	// asked) and copies the array, on the main thread like every store call
	// here.
	unsafe {
		let () = msg_send![data, setProxyConfigurations: &*NSArray::<AnyObject>::new()];
	}
	tracing::debug!("website data store routed directly again");
}

/// Routes `data`'s connections through `proxy`: every one for a proxy of a
/// realm, else all but those to this machine's own addresses.
fn route(data: &WKWebsiteDataStore, network: Network, proxy: WebProxy<'_>) {
	let text = |s: &str| CString::new(s).ok();
	let (Some(host), Some(port), Some(user), Some(password)) =
		(text(proxy.host), text(&proxy.port.to_string()), text(proxy.user), text(proxy.password))
	else {
		tracing::warn!("a web view proxy's address holds a NUL; its page loads directly");
		return;
	};
	// SAFETY: Network's constructors return +1 references to its objects
	// (Objective-C objects), each taken over once; the endpoint is retained
	// by the configuration; `setProxyConfigurations:` exists (`proxies`)
	// and copies the array, on the main thread like every store call here.
	unsafe {
		let endpoint = (network.endpoint)(host.as_ptr(), port.as_ptr());
		let Some(endpoint) = Retained::<AnyObject>::from_raw(endpoint.cast()) else {
			tracing::warn!("Network made no proxy endpoint; the page loads directly");
			return;
		};
		let at = Retained::as_ptr(&endpoint).cast_mut().cast();
		let config = match proxy.protocol {
			WebProxyProtocol::Http => (network.connect)(at, std::ptr::null_mut()),
			WebProxyProtocol::Socks5 => (network.socks5)(at),
		};
		let Some(config) = Retained::<AnyObject>::from_raw(config.cast()) else {
			tracing::warn!("Network made no proxy configuration; the page loads directly");
			return;
		};
		let raw = Retained::as_ptr(&config).cast_mut().cast();
		if !proxy.user.is_empty() {
			(network.login)(raw, user.as_ptr(), password.as_ptr());
		}
		if proxy.realm.is_none() {
			for own in [c"localhost", c"127.0.0.1", c"::1"] {
				(network.exclude)(raw, own.as_ptr());
			}
		}
		let configs = NSArray::from_retained_slice(&[config]);
		let () = msg_send![data, setProxyConfigurations: &*configs];
	}
	tracing::debug!("website data store routed through a proxy");
}

/// The website data store every page of `store` shares: the default one or
/// profile `name`'s ([`store`]); `None` for a private one (each private
/// page has its own).
pub fn shared(store: WebStore<'_>, mtm: MainThreadMarker) -> Option<Retained<WKWebsiteDataStore>> {
	match store {
		// SAFETY: a plain class getter on the main thread.
		WebStore::Default => Some(unsafe { WKWebsiteDataStore::defaultDataStore(mtm) }),
		WebStore::Named(name) => Some(self::store(name, mtm)),
		WebStore::Private => None,
	}
}

/// Erases every cookie, storage and cache entry of `data`, then runs
/// `then` on the main thread.
pub fn erase(data: &WKWebsiteDataStore, mtm: MainThreadMarker, then: impl Fn() + 'static) {
	let done = RcBlock::new(move || {
		tracing::debug!("website data erased");
		then();
	});
	// SAFETY: plain class and property reads on the main thread; WebKit
	// copies the block and calls it on the main thread.
	unsafe {
		let all = WKWebsiteDataStore::allWebsiteDataTypes(mtm);
		data.removeDataOfTypes_modifiedSince_completionHandler(&all, &NSDate::distantPast(), &done);
	}
}

/// The website data store of profile `name`.
fn store(name: &str, mtm: MainThreadMarker) -> Retained<WKWebsiteDataStore> {
	STORES.with_borrow_mut(|stores| {
		stores
			.entry(name.to_owned())
			.or_insert_with(|| {
				let persistent = WKWebsiteDataStore::class()
					.metaclass()
					.responds_to(sel!(dataStoreForIdentifier:));
				// (`NSUUID::from_bytes` fails objc2's message verification.)
				let id = NSUUID::initWithUUIDString(
					NSUUID::alloc(),
					&NSString::from_str(&uuid_text(profile_id(name))),
				);
				if persistent && let Some(id) = id {
					tracing::debug!(persistent = true, "website data store opened");
					// SAFETY: the selector exists (checked above); a valid UUID.
					unsafe { WKWebsiteDataStore::dataStoreForIdentifier(&id, mtm) }
				} else {
					tracing::debug!(persistent = false, "website data store opened");
					// SAFETY: a plain class constructor on the main thread.
					unsafe { WKWebsiteDataStore::nonPersistentDataStore(mtm) }
				}
			})
			.clone()
	})
}

/// The data store id of profile `name`: the same for a name in every run
/// (FNV-1a, 128 bits, as an RFC 9562 version 8 UUID).
fn profile_id(name: &str) -> [u8; 16] {
	let hash = stencil_hash::fnv1a_128(format!("stencil.webview.profile:{name}").as_bytes());
	let mut id = hash.to_be_bytes();
	id[6] = (id[6] & 0x0f) | 0x80;
	id[8] = (id[8] & 0x3f) | 0x80;
	id
}

/// `id` in the UUID text form (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`).
fn uuid_text(id: [u8; 16]) -> String {
	let d = hex::encode(&id);
	format!("{}-{}-{}-{}-{}", &d[..8], &d[8..12], &d[12..16], &d[16..20], &d[20..])
}

/// Every cookie of `cookies`, answered to `target` as call `call`.
#[cfg(feature = "webview-drive")]
pub fn all(cookies: &WKHTTPCookieStore, target: Target, call: u64) {
	let done = RcBlock::new(move |list: std::ptr::NonNull<NSArray<NSHTTPCookie>>| {
		// SAFETY: WebKit hands a valid array for the call's duration.
		let list = unsafe { list.as_ref() };
		tracing::debug!(count = list.len(), "cookies read");
		let result = Ok(WebAnswer::Cookies(list.iter().map(|c| cookie(&c)).collect()));
		target.report(WebViewEvent::Answer { call, result });
	});
	// SAFETY: WebKit copies the block and calls it on the main thread.
	unsafe { cookies.getAllCookies(&done) };
}

/// Stores `cookie`, answered to `target` as call `call`; an invalid cookie
/// answers at once.
#[cfg(feature = "webview-drive")]
pub fn set(
	cookies: &WKHTTPCookieStore,
	cookie: &WebCookie,
	target: Target,
	call: u64,
) -> Option<Result<WebAnswer, String>> {
	let Some(native) = native(cookie) else {
		tracing::debug!("a cookie was not valid");
		return Some(Err(format!(
			"the cookie {:?} of {:?} is not valid",
			cookie.name, cookie.domain
		)));
	};
	let done = RcBlock::new(move || {
		tracing::debug!("cookie stored");
		target.report(WebViewEvent::Answer { call, result: Ok(WebAnswer::Done) });
	});
	// SAFETY: WebKit copies the block and calls it on the main thread.
	unsafe { cookies.setCookie_completionHandler(&native, Some(&done)) };
	None
}

/// Deletes the cookie called `name` of `domain` and `path` (none is no
/// error), answered to `target` as call `call`.
#[cfg(feature = "webview-drive")]
pub fn delete(
	cookies: &WKHTTPCookieStore,
	name: String,
	domain: String,
	path: String,
	target: Target,
	call: u64,
) {
	let store = cookies.retain();
	let found = RcBlock::new(move |list: std::ptr::NonNull<NSArray<NSHTTPCookie>>| {
		// SAFETY: WebKit hands a valid array for the call's duration.
		let list = unsafe { list.as_ref() };
		let matching = list.iter().find(|c| {
			c.name().to_string() == name
				&& c.domain().to_string() == domain
				&& c.path().to_string() == path
		});
		let target = target.clone();
		let deleted = matching.is_some();
		let done = RcBlock::new(move || {
			tracing::debug!(deleted, "cookie delete finished");
			target.report(WebViewEvent::Answer { call, result: Ok(WebAnswer::Done) });
		});
		match matching {
			// SAFETY: WebKit copies the block and calls it on the main thread.
			Some(found) => unsafe { store.deleteCookie_completionHandler(&found, Some(&done)) },
			None => done.call(()),
		}
	});
	// SAFETY: WebKit copies the block and calls it on the main thread.
	unsafe { cookies.getAllCookies(&found) };
}

/// `cookie` as a [`WebCookie`].
#[cfg(feature = "webview-drive")]
fn cookie(cookie: &NSHTTPCookie) -> WebCookie {
	let same_site = cookie.sameSitePolicy().map(|policy| {
		let policy = policy.to_string();
		let mut chars = policy.chars();
		chars
			.next()
			.map_or_default(|first| first.to_uppercase().chain(chars).collect())
	});
	WebCookie {
		name: cookie.name().to_string(),
		value: cookie.value().to_string(),
		domain: cookie.domain().to_string(),
		path: cookie.path().to_string(),
		expires: cookie
			.expiresDate()
			.map(|date| date.timeIntervalSince1970()),
		http_only: cookie.isHTTPOnly(),
		secure: cookie.isSecure(),
		same_site,
	}
}

/// `cookie` as an `NSHTTPCookie`, when Foundation takes it.
#[cfg(feature = "webview-drive")]
fn native(cookie: &WebCookie) -> Option<Retained<NSHTTPCookie>> {
	/// `true` as cookie properties spell it.
	const YES: &str = "TRUE";
	let text = |s: &str| -> Retained<AnyObject> {
		Retained::into_super(Retained::into_super(NSString::from_str(s)))
	};
	// SAFETY: immutable Foundation constants.
	let mut keys: Vec<&NSHTTPCookiePropertyKey> =
		unsafe { vec![NSHTTPCookieName, NSHTTPCookieValue, NSHTTPCookieDomain, NSHTTPCookiePath] };
	let mut values =
		vec![text(&cookie.name), text(&cookie.value), text(&cookie.domain), text(&cookie.path)];
	if let Some(expires) = cookie.expires {
		// SAFETY: an immutable Foundation constant.
		keys.push(unsafe { NSHTTPCookieExpires });
		values.push(Retained::into_super(Retained::into_super(
			NSDate::dateWithTimeIntervalSince1970(expires),
		)));
	}
	if cookie.secure {
		// SAFETY: an immutable Foundation constant.
		keys.push(unsafe { NSHTTPCookieSecure });
		values.push(text(YES));
	}
	let http_only = NSString::from_str("HttpOnly");
	if cookie.http_only {
		// CFNetwork's `HttpOnly` property; Foundation names no constant.
		keys.push(&http_only);
		values.push(text(YES));
	}
	if let Some(policy) = &cookie.same_site {
		// SAFETY: immutable Foundation constants.
		let policy = unsafe {
			match policy.to_ascii_lowercase().as_str() {
				"lax" => Some(NSHTTPCookieSameSiteLax),
				"strict" => Some(NSHTTPCookieSameSiteStrict),
				_ => None,
			}
		};
		if let Some(policy) = policy {
			// SAFETY: an immutable Foundation constant.
			keys.push(unsafe { NSHTTPCookieSameSitePolicy });
			values.push(text(&policy.to_string()));
		}
	}
	let values: Vec<&AnyObject> = values.iter().map(|v| &**v).collect();
	let properties = NSDictionary::from_slices(&keys, &values);
	// SAFETY: a dictionary of cookie property keys to strings and a date.
	unsafe { NSHTTPCookie::cookieWithProperties(&properties) }
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn profile_ids_are_stable_distinct_version_8_uuids() {
		let agent = profile_id("agent");
		assert_eq!(agent, profile_id("agent"));
		assert_ne!(agent, profile_id("agent2"));
		assert_eq!(agent[6] >> 4, 8, "version 8");
		assert_eq!(agent[8] >> 6, 0b10, "RFC 9562 variant");
		// The id names the profile's data on disk: it must never change.
		assert_eq!(uuid_text(agent), uuid_text(profile_id("agent")));
		assert_eq!(uuid_text([0xab; 16]), "abababab-abab-abab-abab-abababababab");
	}
}
