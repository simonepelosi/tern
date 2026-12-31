//! The user's number and clock conventions as the system formats numbers
//! and times: the decimal and digit-group separators of the effective
//! numeric locale, and whether its short time reads on a 12-hour clock
//! (macOS/iOS `CFLocaleCopyCurrent`, whose date formatters follow the
//! 24-Hour Time setting; the regional settings on Windows
//! `GetLocaleInfoEx(LOCALE_NAME_USER_DEFAULT)`; `LC_ALL`/`LC_NUMERIC`/
//! `LC_TIME`/`LANG` on Linux through `newlocale`, which leaves the process
//! locale alone, after the desktop's own clock switch where it has one;
//! and the browser's default `Intl` locale on the web).
//! The user's preferred languages are reported separately from these formats.

/// A locale's number separators.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NumberFormat {
	/// Between the integer and the fraction (`.`, `,`).
	pub decimal: char,
	/// Between digit groups (`,`, `.`, U+00A0, U+202F, `'`); `None` when
	/// the locale writes none.
	pub group:   Option<char>,
}

impl NumberFormat {
	/// The format of separator texts (their first characters).
	#[cfg_attr(
		not(any(target_vendor = "apple", windows, target_os = "linux", test)),
		expect(dead_code, reason = "no system query on this target")
	)]
	fn of(decimal: &str, group: &str) -> Option<Self> {
		let decimal = decimal.chars().next()?;
		Some(Self { decimal, group: group.chars().next() })
	}
}

/// Whether the user's clock is 12-hour (`3:05 PM`) rather than 24-hour
/// (`15:05`), or `None` where the system can't tell.
pub fn hour12() -> Option<bool> {
	let hour12 = imp::hour12();
	if hour12.is_none() {
		tracing::debug!("no system time format");
	}
	hour12
}

/// Whether an LDML time pattern (Apple's and ICU's; Windows' use the same
/// hour letters) shows a 12-hour clock: its first hour field is `h` or `K`
/// rather than `H` or `k`, outside `'quoted'` text. `None` without one.
#[cfg_attr(
	not(any(target_vendor = "apple", windows, test)),
	expect(dead_code, reason = "no LDML patterns on this target")
)]
fn pattern_hour12(pattern: &str) -> Option<bool> {
	let mut quoted = false;
	for c in pattern.chars() {
		match c {
			'\'' => quoted = !quoted,
			'h' | 'K' if !quoted => return Some(true),
			'H' | 'k' if !quoted => return Some(false),
			_ => {},
		}
	}
	None
}

/// Whether a `strftime` time format (`nl_langinfo(T_FMT)`) shows a 12-hour
/// clock: its first hour conversion is `%I`, `%l` or `%r` (or an `%p`
/// comes first) rather than `%H`, `%k`, `%T` or `%R`. `None` without one.
#[cfg_attr(
	not(any(target_os = "linux", test)),
	expect(dead_code, reason = "no strftime formats on this target")
)]
fn strftime_hour12(format: &str) -> Option<bool> {
	let mut chars = format.chars();
	while let Some(c) = chars.next() {
		if c != '%' {
			continue;
		}
		// Flags, a width and the `E`/`O` modifiers come before the
		// conversion.
		let mut spec = chars.next()?;
		while matches!(spec, 'E' | 'O' | '-' | '_' | '0'..='9' | '^' | '#') {
			spec = chars.next()?;
		}
		match spec {
			'I' | 'l' | 'r' | 'p' | 'P' => return Some(true),
			'H' | 'k' | 'T' | 'R' => return Some(false),
			_ => {},
		}
	}
	None
}

/// Whether a desktop clock setting as `gsettings get` prints it reads on a
/// 12-hour clock: GNOME's `'12h'`/`'24h'`, Cinnamon's `clock-use-24h`
/// `true`/`false`. `None` for anything else.
#[cfg_attr(
	not(any(target_os = "linux", test)),
	expect(dead_code, reason = "no desktop clock settings on this target")
)]
fn gsettings_hour12(value: &str) -> Option<bool> {
	match value.trim() {
		"'12h'" | "false" => Some(true),
		"'24h'" | "true" => Some(false),
		_ => None,
	}
}

/// The user's number format, or `None` where the system can't tell.
pub fn number_format() -> Option<NumberFormat> {
	let format = imp::number_format();
	if format.is_none() {
		tracing::debug!("no system number format");
	}
	format
}

/// The user's preferred language tags, most preferred first.
///
/// Returns an empty list when no language preference is available.
pub fn preferred_languages() -> Vec<String> {
	preferred::languages()
}

#[cfg(any(target_os = "linux", target_os = "android", test))]
fn parse_posix_locales(values: impl IntoIterator<Item = impl AsRef<str>>) -> Vec<String> {
	let mut languages: Vec<String> = Vec::new();
	for value in values {
		for part in value.as_ref().split(':') {
			let tag = part.split(['.', '@']).next().unwrap_or_default().trim();
			if tag.is_empty() || tag.eq_ignore_ascii_case("C") || tag.eq_ignore_ascii_case("POSIX") {
				continue;
			}
			if !languages.iter().any(|existing| {
				existing.len() == tag.len()
					&& existing
						.bytes()
						.zip(tag.bytes())
						.all(|(a, b)| a.eq_ignore_ascii_case(&if b == b'_' { b'-' } else { b }))
			}) {
				languages.push(tag.replace('_', "-"));
			}
		}
	}
	languages
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn environment_languages() -> Vec<String> {
	parse_posix_locales(
		["LANGUAGE", "LC_ALL", "LC_MESSAGES", "LANG"]
			.into_iter()
			.filter_map(|name| std::env::var(name).ok()),
	)
}

#[cfg(any(target_vendor = "apple", windows, target_os = "linux"))]
use imp as preferred;

#[cfg(target_os = "android")]
mod preferred {
	use jni::{JavaVM, errors::Result, jni_sig, jni_str, objects::JString};
	use stencil_os::device::property;

	fn java_languages() -> Option<Vec<String>> {
		let app = crate::android::activity()?;
		// SAFETY: AndroidApp's VM pointer is valid for the process lifetime.
		let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
		vm.attach_current_thread(|env| -> Result<Vec<String>> {
			let list = env
				.call_static_method(
					jni_str!("android/os/LocaleList"),
					jni_str!("getDefault"),
					jni_sig!("()Landroid/os/LocaleList;"),
					&[],
				)?
				.l()?;
			let tags = env
				.call_method(&list, jni_str!("toLanguageTags"), jni_sig!("()Ljava/lang/String;"), &[])?
				.l()?;
			let tags = env.cast_local::<JString>(tags)?.try_to_string(env)?;
			Ok(tags
				.split(',')
				.filter(|tag| !tag.is_empty())
				.map(str::to_owned)
				.collect())
		})
		.ok()
	}

	pub(super) fn languages() -> Vec<String> {
		if let Some(languages) = java_languages().filter(|languages| !languages.is_empty()) {
			return languages;
		}
		// Before the app attaches (or before LocaleList on API 24), read the
		// device's configured locale. Older Android split language and region.
		let tag = property(c"persist.sys.locale")
			.or_else(|| {
				let mut language = property(c"persist.sys.language")?;
				if let Some(region) = property(c"persist.sys.country") {
					language.push('-');
					language.push_str(&region);
				}
				Some(language)
			})
			.or_else(|| property(c"ro.product.locale"));
		tag.map_or_else(super::environment_languages, |tag| super::parse_posix_locales([tag]))
	}
}

#[cfg(target_arch = "wasm32")]
use imp as preferred;

#[cfg(target_arch = "wasm32")]
mod imp {
	use js_sys::{Array, Function, Object, Reflect};
	use wasm_bindgen::{JsCast, JsValue};

	use super::NumberFormat;

	pub(super) fn languages() -> Vec<String> {
		let Some(window) = web_sys::window() else {
			return Vec::new();
		};
		let navigator = window.navigator();
		let mut languages = property(&navigator, "languages")
			.and_then(|value| value.dyn_into::<Array>().ok())
			.map_or_default(|languages| {
				languages
					.iter()
					.filter_map(|tag| tag.as_string())
					.filter(|tag| !tag.is_empty())
					.collect::<Vec<_>>()
			});
		if languages.is_empty()
			&& let Some(language) = navigator.language().filter(|tag| !tag.is_empty())
		{
			languages.push(language);
		}
		languages
	}

	pub(super) fn number_format() -> Option<NumberFormat> {
		let formatter = intl("NumberFormat", &Array::new())?;
		let parts = method(&formatter, "formatToParts")?
			.call1(&formatter, &JsValue::from_f64(12345.6))
			.ok()?
			.dyn_into::<Array>()
			.ok()?;
		let mut decimal = None;
		let mut group = None;
		for part in parts.iter() {
			let Some(kind) = property(&part, "type").and_then(|value| value.as_string()) else {
				continue;
			};
			let separator = match kind.as_str() {
				"decimal" => &mut decimal,
				"group" => &mut group,
				_ => continue,
			};
			*separator = property(&part, "value")
				.and_then(|value| value.as_string())
				.and_then(|text| text.chars().next());
		}
		Some(NumberFormat { decimal: decimal?, group })
	}

	pub(super) fn hour12() -> Option<bool> {
		let options = Object::new();
		Reflect::set(&options, &"timeStyle".into(), &"short".into()).ok()?;
		let args = Array::new();
		args.push(&JsValue::UNDEFINED);
		args.push(&options);
		let formatter = intl("DateTimeFormat", &args)?;
		let resolved = method(&formatter, "resolvedOptions")?
			.call0(&formatter)
			.ok()?;
		property(&resolved, "hour12")?.as_bool()
	}

	fn property(target: &JsValue, name: &str) -> Option<JsValue> {
		Reflect::get(target, &JsValue::from_str(name)).ok()
	}

	fn method(target: &JsValue, name: &str) -> Option<Function> {
		property(target, name)?.dyn_into().ok()
	}

	// Reflective calls keep absent Intl support and JS exceptions fallible.
	fn intl(name: &str, args: &Array) -> Option<JsValue> {
		let intl = property(&js_sys::global(), "Intl")?;
		let constructor = method(&intl, name)?;
		Reflect::construct(&constructor, args).ok()
	}
}

#[cfg(not(any(
	target_vendor = "apple",
	windows,
	target_os = "linux",
	target_os = "android",
	target_arch = "wasm32"
)))]
mod preferred {
	pub(super) const fn languages() -> Vec<String> {
		Vec::new()
	}
}

#[cfg(target_vendor = "apple")]
mod imp {
	use std::ffi::c_void;

	use super::NumberFormat;

	type CFTypeRef = *const c_void;
	type CFStringRef = *const c_void;
	type CFIndex = isize;

	/// `kCFDateFormatterNoStyle`.
	const NO_STYLE: CFIndex = 0;
	/// `kCFDateFormatterShortStyle`.
	const SHORT_STYLE: CFIndex = 1;

	#[link(name = "CoreFoundation", kind = "framework")]
	unsafe extern "C" {
		static kCFLocaleDecimalSeparator: CFStringRef;
		static kCFLocaleGroupingSeparator: CFStringRef;
		fn CFLocaleCopyCurrent() -> CFTypeRef;
		fn CFLocaleCopyPreferredLanguages() -> CFTypeRef;
		fn CFArrayGetCount(array: CFTypeRef) -> CFIndex;
		fn CFArrayGetValueAtIndex(array: CFTypeRef, index: CFIndex) -> CFTypeRef;
		fn CFLocaleGetValue(locale: CFTypeRef, key: CFStringRef) -> CFTypeRef;
		fn CFDateFormatterCreate(
			allocator: CFTypeRef,
			locale: CFTypeRef,
			date_style: CFIndex,
			time_style: CFIndex,
		) -> CFTypeRef;
		fn CFDateFormatterGetFormat(formatter: CFTypeRef) -> CFStringRef;
		fn CFStringGetLength(string: CFStringRef) -> CFIndex;
		fn CFStringGetCharacterAtIndex(string: CFStringRef, index: CFIndex) -> u16;
		fn CFRelease(object: CFTypeRef);
	}

	/// The text of a `CFString` (UTF-16, lossily).
	fn text(string: CFStringRef) -> String {
		if string.is_null() {
			return String::new();
		}
		// SAFETY: callers pass a live CFString.
		let len = unsafe { CFStringGetLength(string) };
		let units: Vec<u16> = (0..len)
			.map(|i| {
				// SAFETY: `i` is within the live string.
				unsafe { CFStringGetCharacterAtIndex(string, i) }
			})
			.collect();
		String::from_utf16_lossy(&units)
	}

	pub(super) fn languages() -> Vec<String> {
		// SAFETY: CoreFoundation returns an owned array of CFStrings. Each
		// index is in bounds and its string is read before releasing the array.
		unsafe {
			let array = CFLocaleCopyPreferredLanguages();
			if array.is_null() {
				return Vec::new();
			}
			let languages = (0..CFArrayGetCount(array))
				.map(|index| text(CFArrayGetValueAtIndex(array, index)))
				.filter(|tag| !tag.is_empty())
				.collect();
			CFRelease(array);
			languages
		}
	}

	pub(super) fn number_format() -> Option<NumberFormat> {
		// SAFETY: plain CoreFoundation calls; the copied locale is released
		// after its values (which it owns) are read.
		unsafe {
			let locale = CFLocaleCopyCurrent();
			if locale.is_null() {
				return None;
			}
			let decimal = text(CFLocaleGetValue(locale, kCFLocaleDecimalSeparator));
			let group = text(CFLocaleGetValue(locale, kCFLocaleGroupingSeparator));
			CFRelease(locale);
			NumberFormat::of(&decimal, &group)
		}
	}

	pub(super) fn hour12() -> Option<bool> {
		// SAFETY: plain CoreFoundation calls; the formatter's format is read
		// before the formatter (which owns it) and the locale are released.
		unsafe {
			let locale = CFLocaleCopyCurrent();
			if locale.is_null() {
				return None;
			}
			let formatter = CFDateFormatterCreate(std::ptr::null(), locale, NO_STYLE, SHORT_STYLE);
			CFRelease(locale);
			if formatter.is_null() {
				return None;
			}
			let pattern = text(CFDateFormatterGetFormat(formatter));
			CFRelease(formatter);
			super::pattern_hour12(&pattern)
		}
	}
}

#[cfg(windows)]
mod imp {
	use windows_sys::Win32::{
		Globalization::{
			GetLocaleInfoEx, GetUserDefaultLocaleName, GetUserPreferredUILanguages, LOCALE_SDECIMAL,
			LOCALE_SSHORTTIME, LOCALE_STHOUSAND, MUI_LANGUAGE_NAME,
		},
		System::SystemServices::LOCALE_NAME_MAX_LENGTH,
	};

	use super::NumberFormat;

	/// Units of the answer buffer (separators are at most four units, time
	/// formats at most 80).
	const UNITS: usize = 80;

	/// The user default locale's `kind` text.
	fn info(kind: u32) -> String {
		let mut buf = [0u16; UNITS];
		// SAFETY: a null name is LOCALE_NAME_USER_DEFAULT; `buf` holds
		// UNITS units.
		let n = unsafe { GetLocaleInfoEx(std::ptr::null(), kind, buf.as_mut_ptr(), UNITS as i32) };
		// The count includes the terminating NUL; 0 is a failure.
		let n = usize::try_from(n).unwrap_or(0).saturating_sub(1).min(UNITS);
		String::from_utf16_lossy(&buf[..n])
	}

	pub(super) fn languages() -> Vec<String> {
		let mut count = 0;
		let mut len = 0;
		// SAFETY: A null buffer and zero length ask Windows for the required
		// size.
		let ok = unsafe {
			GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, std::ptr::null_mut(), &mut len)
		};
		if ok != 0 && len != 0 {
			let mut buf = vec![0; len as usize];
			// SAFETY: `buf` is writable and holds `len` UTF-16 code units.
			let ok = unsafe {
				GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, buf.as_mut_ptr(), &mut len)
			};
			if ok != 0 && count != 0 {
				return buf
					.split(|unit| *unit == 0)
					.take(count as usize)
					.map(String::from_utf16_lossy)
					.collect();
			}
		}
		let mut buf = [0; LOCALE_NAME_MAX_LENGTH as usize];
		// SAFETY: `buf` holds the specified number of UTF-16 code units.
		let len =
			unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), LOCALE_NAME_MAX_LENGTH as i32) };
		// The count includes the terminating NUL; zero is a failure.
		if len > 1 {
			vec![String::from_utf16_lossy(&buf[..len as usize - 1])]
		} else {
			Vec::new()
		}
	}

	pub(super) fn number_format() -> Option<NumberFormat> {
		NumberFormat::of(&info(LOCALE_SDECIMAL), &info(LOCALE_STHOUSAND))
	}

	pub(super) fn hour12() -> Option<bool> {
		super::pattern_hour12(&info(LOCALE_SSHORTTIME))
	}
}

#[cfg(target_os = "linux")]
mod imp {
	use std::ffi::CStr;

	use super::NumberFormat;

	pub(super) fn languages() -> Vec<String> {
		super::environment_languages()
	}

	/// `item`'s text in `locale`.
	fn info(locale: libc::locale_t, item: libc::nl_item) -> String {
		// SAFETY: `locale` is live; the result is a NUL-terminated string
		// valid until the locale is freed.
		let p = unsafe { libc::nl_langinfo_l(item, locale) };
		if p.is_null() {
			return String::new();
		}
		// SAFETY: as above.
		unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
	}

	pub(super) fn number_format() -> Option<NumberFormat> {
		// SAFETY: `""` takes the category from the environment; a null
		// base makes a new object, freed below.
		let locale =
			unsafe { libc::newlocale(libc::LC_NUMERIC_MASK, c"".as_ptr(), std::ptr::null_mut()) };
		if locale.is_null() {
			tracing::warn!("newlocale failed; no numeric locale");
			return None;
		}
		let format = NumberFormat::of(&info(locale, libc::RADIXCHAR), &info(locale, libc::THOUSEP));
		// SAFETY: made by newlocale above and no longer used.
		unsafe { libc::freelocale(locale) };
		format
	}

	pub(super) fn hour12() -> Option<bool> {
		if let Some(hour12) = desktop_hour12() {
			return Some(hour12);
		}
		// SAFETY: as in `number_format`, for the time category.
		let locale =
			unsafe { libc::newlocale(libc::LC_TIME_MASK, c"".as_ptr(), std::ptr::null_mut()) };
		if locale.is_null() {
			tracing::warn!("newlocale failed; no time locale");
			return None;
		}
		let hour12 = super::strftime_hour12(&info(locale, libc::T_FMT));
		// SAFETY: made by newlocale above and no longer used.
		unsafe { libc::freelocale(locale) };
		hour12
	}

	/// The desktop's own clock switch, which its panel clock follows
	/// whatever the locale says: GNOME's `clock-format` (also Unity's,
	/// Budgie's and Pantheon's) and Cinnamon's `clock-use-24h`, read with
	/// `gsettings` (straight from dconf, no bus round trip). `None` on other
	/// desktops or when the setting can't be read.
	fn desktop_hour12() -> Option<bool> {
		let desktop = std::env::var("XDG_CURRENT_DESKTOP").ok()?;
		let (schema, key) = desktop.split(':').find_map(|name| match name {
			"GNOME" | "Unity" | "Budgie" | "Pantheon" => {
				Some(("org.gnome.desktop.interface", "clock-format"))
			},
			"X-Cinnamon" => Some(("org.cinnamon.desktop.interface", "clock-use-24h")),
			_ => None,
		})?;
		let output = std::process::Command::new("gsettings")
			.args(["get", schema, key])
			.stdin(std::process::Stdio::null())
			.stderr(std::process::Stdio::null())
			.output()
			.inspect_err(|err| tracing::debug!(error = %err, "cannot run gsettings"))
			.ok()?;
		if !output.status.success() {
			tracing::debug!(schema, key, status = %output.status, "no desktop clock setting");
			return None;
		}
		super::gsettings_hour12(&String::from_utf8_lossy(&output.stdout))
	}
}

#[cfg(not(any(target_vendor = "apple", windows, target_os = "linux", target_arch = "wasm32")))]
mod imp {
	use super::NumberFormat;

	pub(super) const fn number_format() -> Option<NumberFormat> {
		None
	}

	pub(super) const fn hour12() -> Option<bool> {
		None
	}
}

#[cfg(test)]
mod tests {
	use super::{NumberFormat, gsettings_hour12, pattern_hour12, strftime_hour12};

	#[test]
	fn posix_languages_keep_preference_order() {
		assert_eq!(
			super::parse_posix_locales([
				"fr_CA:fr:es_MX.UTF-8@mod:fr-CA",
				"POSIX",
				"C.UTF-8",
				"en_US.UTF-8",
			]),
			["fr-CA", "fr", "es-MX", "en-US"],
		);
		assert!(super::parse_posix_locales(["", ":C:@modifier:posix"]).is_empty());
	}

	#[cfg(any(target_os = "macos", windows))]
	#[test]
	fn the_system_tells_its_languages() {
		let languages = super::preferred_languages();
		assert!(!languages.is_empty());
		assert!(languages.iter().all(|tag| !tag.is_empty()));
	}

	#[test]
	fn time_patterns_tell_the_clock() {
		// Apple/ICU short times and Windows' LOCALE_SSHORTTIME.
		assert_eq!(pattern_hour12("h:mm a"), Some(true));
		assert_eq!(pattern_hour12("HH:mm"), Some(false));
		assert_eq!(pattern_hour12("H.mm"), Some(false));
		assert_eq!(pattern_hour12("tt hh:mm"), Some(true));
		assert_eq!(pattern_hour12("'h' HH:mm"), Some(false), "quoted text is literal");
		assert_eq!(pattern_hour12("mm:ss"), None);
		// glibc's T_FMT: en_US, hu_HU, en_GB, a modified hour, C.
		assert_eq!(strftime_hour12("%r"), Some(true));
		assert_eq!(strftime_hour12("%H:%M:%S"), Some(false));
		assert_eq!(strftime_hour12("%T"), Some(false));
		assert_eq!(strftime_hour12("%OI:%M %p"), Some(true));
		assert_eq!(strftime_hour12("%% %M"), None);
		// GNOME's clock-format and Cinnamon's clock-use-24h.
		assert_eq!(gsettings_hour12("'24h'\n"), Some(false));
		assert_eq!(gsettings_hour12("'12h'\n"), Some(true));
		assert_eq!(gsettings_hour12("true\n"), Some(false));
		assert_eq!(gsettings_hour12("false\n"), Some(true));
		assert_eq!(gsettings_hour12(""), None);
	}

	#[test]
	fn the_system_tells_its_clock() {
		// The regional settings always say (on Linux `LANG` may name a
		// locale that is not installed).
		if cfg!(any(target_os = "macos", windows)) {
			assert!(super::hour12().is_some());
		}
	}

	#[test]
	fn separators_take_their_first_character() {
		assert_eq!(
			NumberFormat::of(",", "\u{a0}"),
			Some(NumberFormat { decimal: ',', group: Some('\u{a0}') })
		);
		assert_eq!(NumberFormat::of(".", ""), Some(NumberFormat { decimal: '.', group: None }));
		assert_eq!(NumberFormat::of("", ","), None);
	}
}
