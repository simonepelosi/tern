//! CoreText backend: thread-safe handles, font descriptors, system font
//! lookup, cascade fallback, sfnt reconstruction from tables, advances and
//! glyph rasterization.

mod raster;

use std::{
	cell::RefCell,
	ffi::c_void,
	hash::Hasher,
	ops::Deref,
	path::Path,
	ptr::{self, NonNull},
	sync::{
		Arc, Once,
		atomic::{AtomicU64, Ordering},
	},
};

use block2::RcBlock;
use harfrust::{
	Tag,
	font::{BuiltinFontFuncs, FontFuncs},
};
use objc2::{AnyThread, rc::Retained};
use objc2_core_foundation::{
	CFCharacterSet, CFData, CFDictionary, CFError, CFNotificationCenter, CFNotificationName,
	CFNotificationSuspensionBehavior, CFNumber, CFRange, CFRetained, CFSet, CFString, CFType, CFURL,
	CGAffineTransform, CGSize, kCFTypeSetCallBacks,
};
use objc2_core_graphics::{CGDataProvider, CGFont, CGPath, CGPathElement, CGPathElementType};
use objc2_core_text::{
	CTFont, CTFontDescriptor, CTFontManagerCopyAvailableFontFamilyNames,
	CTFontManagerCreateFontDescriptorsFromData, CTFontManagerError,
	CTFontManagerRegisterFontsForURL, CTFontManagerScope, CTFontOrientation, CTFontStylisticClass,
	CTFontSymbolicTraits, CTFontTableOptions, CTFontUIFontType, kCTFontCharacterSetAttribute,
	kCTFontFamilyNameAttribute, kCTFontLanguagesAttribute,
	kCTFontManagerRegisteredFontsChangedNotification, kCTFontSymbolicTrait, kCTFontTraitsAttribute,
	kCTFontVariationAttribute, kCTFontWeightTrait,
};
use objc2_foundation::NSData;
use skrifa::{
	FontRef, MetadataProvider,
	raw::{FontData, FontRead, tables::fvar::Fvar},
};
use smallvec::SmallVec;
use stencil_hash::{HashMap, HashSet};

pub use self::raster::{glyph_mask, rasterize};
#[cfg(feature = "gfx")]
pub use self::raster::{prepare_raster, rasterize_prepared};
use super::shared::SharedFaces;
use crate::fonts::{
	Face, FaceData, FaceId, FaceStyle, FamilyInfo, FontInstance, FontSystem, Presentation,
	SYSTEM_MONO, SYSTEM_UI, WGHT, emoji_presentation, family_key, interpolate, match_face,
	width_axis_range, width_percent,
};

/// Point size used for size-independent CoreText handles (matching, fallback).
const BASE_SIZE: f64 = 16.0;

/// A retained CoreText/CoreGraphics font object that may cross threads.
pub struct Cf<T>(pub CFRetained<T>);

#[allow(
	clippy::non_send_fields_in_send_ty,
	reason = "CTFont is immutable and documented thread-safe; objc2 conservatively marks it !Send"
)]
// SAFETY: `CTFont` and `CGFont` are immutable once created and Apple documents
// Core Text font objects as safe to use from any thread.
unsafe impl Send for Cf<CTFont> {}
// SAFETY: see the `Send` impl; shared access never mutates the font.
unsafe impl Sync for Cf<CTFont> {}
#[allow(
	clippy::non_send_fields_in_send_ty,
	reason = "CGFont is immutable and documented thread-safe; objc2 conservatively marks it !Send"
)]
// SAFETY: `CGFont` is an immutable, thread-safe CoreGraphics object.
unsafe impl Send for Cf<CGFont> {}
// SAFETY: see the `Send` impl; shared access never mutates the font.
unsafe impl Sync for Cf<CGFont> {}

impl<T> Deref for Cf<T> {
	type Target = T;

	fn deref(&self) -> &T {
		&self.0
	}
}

/// Tag as the signed integer CoreText uses for variation axis identifiers.
fn tag_number(tag: Tag) -> CFRetained<CFNumber> {
	CFNumber::new_i64(i64::from(u32::from_be_bytes(tag.to_be_bytes())))
}

/// Descriptor carrying `kCTFontVariationAttribute` for `variations`, or `None`
/// when there is nothing to vary.
fn variation_descriptor(variations: &[(Tag, f32)]) -> Option<CFRetained<CTFontDescriptor>> {
	if variations.is_empty() {
		return None;
	}
	let keys: SmallVec<[CFRetained<CFNumber>; 2]> =
		variations.iter().map(|&(tag, _)| tag_number(tag)).collect();
	let values: SmallVec<[CFRetained<CFNumber>; 2]> = variations
		.iter()
		.map(|&(_, value)| CFNumber::new_f64(f64::from(value)))
		.collect();
	let key_refs: SmallVec<[&CFNumber; 2]> = keys.iter().map(|k| &**k).collect();
	let value_refs: SmallVec<[&CFNumber; 2]> = values.iter().map(|v| &**v).collect();
	let axes = CFDictionary::<CFNumber, CFNumber>::from_slices(&key_refs, &value_refs);
	// SAFETY: reading an immutable CoreText constant.
	let key: &CFString = unsafe { kCTFontVariationAttribute };
	let value: &CFType = &axes;
	let attributes = CFDictionary::<CFString, CFType>::from_slices(&[key], &[value]);
	// SAFETY: the dictionary maps CFString attribute names to CF values.
	Some(unsafe { CTFontDescriptor::with_attributes(attributes.as_opaque()) })
}

/// `font` at `px` with `variations` applied and an optional font matrix
/// (synthetic italic skew).
pub fn derive(
	font: &CTFont,
	px: f64,
	matrix: Option<&CGAffineTransform>,
	variations: &[(Tag, f32)],
) -> CFRetained<CTFont> {
	let descriptor = variation_descriptor(variations);
	let matrix = matrix.map_or(ptr::null(), ptr::from_ref);
	// SAFETY: `matrix` is null or points at a live transform for the call.
	unsafe { font.copy_with_attributes(px, matrix, descriptor.as_deref()) }
}

/// Immutable, toll-free bridge to `CFData` for both `CGFont` providers and
/// CoreText's collection descriptors. The native object owns a share of the
/// backing allocation independently of the face or font system.
fn shared_font_data(data: &FaceData) -> Retained<NSData> {
	let owner = data.clone();
	let bytes: &[u8] = data;
	let release = RcBlock::new(move |_: NonNull<c_void>, _: usize| {
		// The block, not NSData's default free(), owns the byte storage.
		let _keep_alive = &owner;
	});
	// SAFETY: this is immutable NSData over the exact pointer and length of
	// one shared slice. Its copied deallocator block retains the Arc behind
	// that slice until NSData is done with it, even if a descriptor or font
	// outlives the caller. Block disposal drops that share on any thread
	// (FaceData's backing is Send + Sync); neither side frees the raw pointer.
	unsafe {
		NSData::initWithBytesNoCopy_length_deallocator(
			NSData::alloc(),
			NonNull::from(bytes).cast(),
			bytes.len(),
			Some(&release),
		)
	}
}

/// `CTFont` for a `CGFont` at the base matching size.
pub fn ctfont_from_cgfont(font: &CGFont) -> CFRetained<CTFont> {
	// SAFETY: a null matrix selects the identity transform.
	unsafe { CTFont::with_graphics_font(font, BASE_SIZE, ptr::null(), None) }
}

/// The system UI font (`-apple-system`, `system-ui`).
pub fn system_ui_font() -> Option<CFRetained<CTFont>> {
	// SAFETY: plain constructor; `None` selects the current system language.
	unsafe { CTFont::new_ui_font_for_language(CTFontUIFontType::System, BASE_SIZE, None) }
}

/// `font` with `traits` added, when the family has such a member.
pub fn with_traits(font: &CTFont, traits: CTFontSymbolicTraits) -> Option<CFRetained<CTFont>> {
	// SAFETY: a null matrix keeps the original font matrix.
	unsafe { font.copy_with_symbolic_traits(0.0, ptr::null(), traits, traits) }
}

/// CSS `font-weight` to the `kCTFontWeightTrait` scale Chrome uses on macOS.
fn ns_weight(css: f32) -> f64 {
	const TABLE: [(f32, f64); 9] = [
		(100.0, -0.8),
		(200.0, -0.6),
		(300.0, -0.4),
		(400.0, 0.0),
		(500.0, 0.23),
		(600.0, 0.3),
		(700.0, 0.4),
		(800.0, 0.56),
		(900.0, 0.62),
	];
	interpolate(&TABLE, css)
}

/// CSS weight of a `kCTFontWeightTrait` on the `NSFontWeight` scale
/// ([`ns_weight`] inverted).
fn css_weight(ns: f64) -> f32 {
	const TABLE: [(f32, f64); 9] = [
		(-0.8, 100.0),
		(-0.6, 200.0),
		(-0.4, 300.0),
		(0.0, 400.0),
		(0.23, 500.0),
		(0.3, 600.0),
		(0.4, 700.0),
		(0.56, 800.0),
		(0.62, 900.0),
	];
	interpolate(&TABLE, ns as f32) as f32
}

/// An installed family by name at a CSS weight and style, or `None` when
/// CoreText only finds a substitute from another family. Names match by
/// [`family_key`], so `JetBrains Mono Nerd Font` finds the installed
/// `JetBrainsMono Nerd Font`; a listed family's face is picked by CSS font
/// matching ([`matching_member`]), any other name (a PostScript name) by
/// CoreText.
pub fn family_font(
	name: &str,
	weight: f32,
	italic: bool,
	width: f32,
) -> Option<CFRetained<CTFont>> {
	let key = family_key(name);
	if let Some(installed) = installed_family(&key)
		&& let Some(member) = matching_member(&key, &installed, weight, italic, width)
	{
		// SAFETY: a null matrix selects the identity transform.
		return Some(unsafe { CTFont::with_font_descriptor(&member, BASE_SIZE, ptr::null()) });
	}
	let accepts = |font: &CTFont| {
		// SAFETY: plain getters on a live font.
		let (found, postscript) = unsafe { (font.family_name(), font.post_script_name()) };
		family_key(&found.to_string()) == key || family_key(&postscript.to_string()) == key
	};
	let font = descriptor_font(name, weight, italic);
	accepts(&font).then_some(font)
}

/// A face of an installed family as CSS font matching sees it.
struct Member {
	/// Its descriptor, which makes the font.
	descriptor: CFRetained<CTFontDescriptor>,
	/// Its style. The weight is the `OS/2` table's `usWeightClass`, or for
	/// an instance of a variable font (which shares that table with its
	/// siblings) its `kCTFontWeightTrait`; the width is that of the `OS/2`
	/// `usWidthClass`.
	style:      FaceStyle,
}

thread_local! {
	/// The faces of installed families by [`family_key`], as of an
	/// [`installed_generation`]: listing them makes a font of each.
	static MEMBERS: RefCell<HashMap<String, (u64, Vec<Member>)>> =
		RefCell::new(HashMap::default());
}

/// The descriptor of the face CSS font matching (CSS Fonts 4 §5.2: width
/// closest to normal, then style, then weight) picks from installed family
/// `family` (key `key`) at `weight` and style; `None` when CoreText lists
/// no face of it.
///
/// Not CoreText's own matching on `kCTFontWeightTrait`: that trait follows
/// `NSFontWeight` in Apple's fonts (Light -0.4) but its own mapping of
/// `usWeightClass` in others (Light -0.23, `ExtraLight` -0.4), where asking
/// for weight 300 as -0.4 finds the `ExtraLight` face.
fn matching_member(
	key: &str,
	family: &str,
	weight: f32,
	italic: bool,
	width: f32,
) -> Option<CFRetained<CTFontDescriptor>> {
	let generation = installed_generation();
	MEMBERS.with_borrow_mut(|members| {
		let listed = members.get(key).is_some_and(|(at, _)| *at == generation);
		if !listed {
			members.insert(key.to_owned(), (generation, list_members(key, family)));
		}
		let faces = &members.get(key)?.1;
		match_face(faces, |face| face.style, weight, italic, width)
			.map(|(face, _)| face.descriptor.clone())
	})
}

/// The faces CoreText lists for installed family `family` (key `key`).
fn list_members(key: &str, family: &str) -> Vec<Member> {
	let _span = tracing::debug_span!("font_family_members", family).entered();
	let name = CFString::from_str(family);
	// SAFETY: reading an immutable CoreText constant.
	let family_attr = unsafe { kCTFontFamilyNameAttribute };
	let name_value: &CFType = &name;
	let attributes = CFDictionary::<CFString, CFType>::from_slices(&[family_attr], &[name_value]);
	// SAFETY: the dictionary maps CFString attribute names to CF values.
	let descriptor = unsafe { CTFontDescriptor::with_attributes(attributes.as_opaque()) };
	// SAFETY: plain CoreText query; no mandatory attributes.
	let Some(found) = (unsafe { descriptor.matching_font_descriptors(None) }) else {
		return Vec::new();
	};
	// SAFETY: the array holds only font descriptors.
	let found = unsafe { found.cast_unchecked::<CTFontDescriptor>() };
	let os2 = u32::from_be_bytes(*b"OS/2");
	let fvar = u32::from_be_bytes(*b"fvar");
	let mut faces = Vec::new();
	for descriptor in found.iter() {
		// SAFETY: a null matrix selects the identity transform.
		let font = unsafe { CTFont::with_font_descriptor(&descriptor, BASE_SIZE, ptr::null()) };
		// SAFETY: plain getter on a live font.
		if family_key(&unsafe { font.family_name() }.to_string()) != key {
			continue;
		}
		// SAFETY: plain table copies on a live font.
		let (table, variation) = unsafe {
			let options = CTFontTableOptions::NoOptions;
			(font.table(os2, options), font.table(fvar, options))
		};
		// SAFETY: the table data is immutable while borrowed here.
		let classes = table
			.as_deref()
			.map(|data| unsafe { data.as_bytes_unchecked() });
		let class = |at: usize| {
			classes
				.and_then(|bytes| bytes.get(at..)?.first_chunk())
				.map(|&bytes| u16::from_be_bytes(bytes))
		};
		let weight = match class(4) {
			// Below 100: the old 1–9 scale, which the trait reads better.
			Some(class) if variation.is_none() && class >= 100 => f32::from(class.min(1000)),
			_ => trait_weight(&font),
		};
		let nominal = width_percent(class(6).unwrap_or(5));
		let width = variation
			.as_deref()
			.and_then(|data| {
				// SAFETY: immutable CoreText table data remains live during
				// parsing.
				let bytes = unsafe { data.as_bytes_unchecked() };
				Fvar::read(FontData::new(bytes))
					.ok()
					.and_then(width_axis_range)
			})
			.unwrap_or((nominal, nominal));
		let italic = is_italic(&font);
		faces.push(Member { descriptor, style: FaceStyle { weight, width, italic } });
	}
	faces
}

/// CSS weight of `font`'s `kCTFontWeightTrait` (400 without one).
fn trait_weight(font: &CTFont) -> f32 {
	// SAFETY: reading an immutable CoreText constant.
	let weight_key = unsafe { kCTFontWeightTrait };
	// SAFETY: plain getter on a live font; the traits dictionary maps
	// CFString keys to CFNumbers.
	let traits = unsafe { font.traits() };
	// SAFETY: as above, every value is a CFNumber.
	let traits = unsafe { traits.cast_unchecked::<CFString, CFNumber>() };
	traits
		.get(weight_key)
		.and_then(|ns| ns.as_f64())
		.map_or(400.0, css_weight)
}

/// Changes to the installed and registered fonts seen so far
/// ([`installed_generation`]).
static INSTALLED: AtomicU64 = AtomicU64::new(0);

/// A counter of changes to the fonts CoreText finds, for retrying family
/// lookups that missed: CoreText posts
/// `kCTFontManagerRegisteredFontsChangedNotification` to the distributed
/// center for fonts installed for the user or the session, and to the local
/// one for fonts registered by the process; both are observed from the first
/// call on.
pub fn installed_generation() -> u64 {
	static OBSERVE: Once = Once::new();
	OBSERVE.call_once(|| {
		// SAFETY: reading an immutable CoreText constant.
		let name = unsafe { kCTFontManagerRegisteredFontsChangedNotification };
		#[cfg(target_os = "macos")]
		let distributed = CFNotificationCenter::distributed_center();
		#[cfg(not(target_os = "macos"))]
		let distributed = None;
		let observer = ptr::from_ref(&INSTALLED).cast::<c_void>();
		for center in [distributed, CFNotificationCenter::local_center()]
			.into_iter()
			.flatten()
		{
			// SAFETY: the observer is a static (it is only an identifier here),
			// the callback touches nothing but `INSTALLED`, and the observation
			// lasts as long as the process.
			unsafe {
				center.add_observer(
					observer,
					Some(fonts_changed),
					Some(name),
					ptr::null(),
					CFNotificationSuspensionBehavior::DeliverImmediately,
				);
			}
		}
	});
	INSTALLED.load(Ordering::Relaxed)
}

/// The fonts-changed notification's callback: counts the change.
unsafe extern "C-unwind" fn fonts_changed(
	_center: *mut CFNotificationCenter,
	_observer: *mut c_void,
	_name: *const CFNotificationName,
	_object: *const c_void,
	_info: *const CFDictionary,
) {
	INSTALLED.fetch_add(1, Ordering::Relaxed);
}

/// Registers the font files directly in `dir` (`.ttf`, `.otf`, `.ttc`).
///
/// They are registered for this process, so family lookups find them; it counts
/// the change in [`installed_generation`]. Files already registered are
/// skipped, and a missing folder registers nothing; returns how many files
/// registered.
pub fn register_font_folder(dir: &Path) -> usize {
	let entries = match std::fs::read_dir(dir) {
		Ok(entries) => entries,
		Err(error) => {
			if error.kind() != std::io::ErrorKind::NotFound {
				tracing::warn!(%error, dir = %dir.display(), "cannot read the font folder");
			}
			return 0;
		},
	};
	let mut registered = 0;
	for path in entries.filter_map(|entry| Some(entry.ok()?.path())) {
		let font = path
			.extension()
			.and_then(|ext| ext.to_str())
			.is_some_and(|ext| {
				["ttf", "otf", "ttc"]
					.iter()
					.any(|known| ext.eq_ignore_ascii_case(known))
			});
		let Some(url) = font.then(|| CFURL::from_file_path(&path)).flatten() else {
			continue;
		};
		let mut error: *mut CFError = ptr::null_mut();
		// SAFETY: `url` is a live file URL and `error` an out-pointer CoreText
		// sets to a +1 error only when registration fails.
		let ok =
			unsafe { CTFontManagerRegisterFontsForURL(&url, CTFontManagerScope::Process, &mut error) };
		if ok {
			registered += 1;
		} else if let Some(error) = NonNull::new(error) {
			// SAFETY: the error is CoreText's +1 reference, released here.
			let error = unsafe { CFRetained::from_raw(error) };
			if error.code() != CTFontManagerError::AlreadyRegistered.0 {
				tracing::warn!(%error, path = %path.display(), "cannot register font");
			}
		}
	}
	if registered > 0 {
		INSTALLED.fetch_add(1, Ordering::Relaxed);
		tracing::info!(registered, dir = %dir.display(), "fonts registered");
	}
	registered
}

/// The installed families by [`family_key`], spelled as CoreText lists them,
/// as of an [`installed_generation`]: listing them is a round trip to the
/// font server, which [`prefetch_families`] takes off the main thread.
static FAMILIES: parking_lot::Mutex<Option<(u64, HashMap<String, String>)>> =
	parking_lot::Mutex::new(None);

/// Lists the installed families now (on the caller's thread), so the first
/// text layout finds them listed.
pub fn prefetch_families() {
	drop(families_now());
}

/// [`FAMILIES`], listed again when fonts were installed since.
fn families_now() -> parking_lot::MutexGuard<'static, Option<(u64, HashMap<String, String>)>> {
	let generation = installed_generation();
	let mut families = FAMILIES.lock();
	if families.as_ref().is_none_or(|(at, _)| *at != generation) {
		*families = Some((generation, list_families()));
	}
	families
}

/// The installed family whose [`family_key`] is `key`, spelled as CoreText
/// lists it.
fn installed_family(key: &str) -> Option<String> {
	families_now()
		.as_ref()
		.and_then(|(_, names)| names.get(key).cloned())
}

/// The installed families by [`family_key`] (the first spelling CoreText
/// lists for a key).
fn list_families() -> HashMap<String, String> {
	let _span = tracing::debug_span!("font_discovery").entered();
	let start = std::time::Instant::now();
	// SAFETY: plain CoreText query returning an array of CFStrings.
	let names = unsafe { CTFontManagerCopyAvailableFontFamilyNames() };
	// SAFETY: the array holds only CFStrings.
	let names = unsafe { names.cast_unchecked::<CFString>() };
	tracing::info!(count = names.len(), elapsed = ?start.elapsed(), "font database loaded");
	let mut families = HashMap::default();
	for name in names.iter() {
		let name = name.to_string();
		families.entry(family_key(&name)).or_insert(name);
	}
	families
}

/// The installed families as [`installed_families`] last listed them, and
/// the [`installed_generation`] it listed them at.
static LISTING: parking_lot::Mutex<Option<(u64, Arc<[FamilyInfo]>)>> =
	parking_lot::Mutex::new(None);

/// The installed families, each once, with whether each is fixed-pitch;
/// listed again when fonts were installed since.
pub fn installed_families(_fonts: &FontSystem) -> Arc<[FamilyInfo]> {
	let generation = installed_generation();
	let mut listing = LISTING.lock();
	if let Some((at, families)) = listing.as_ref()
		&& *at == generation
	{
		return Arc::clone(families);
	}
	let families = list_installed();
	*listing = Some((generation, Arc::clone(&families)));
	families
}

/// Every installed family CoreText lists (leaving out hidden `.`-prefixed
/// ones and `LastResort`): fixed-pitch when a face of it has the monospace
/// trait, symbolic when its regular face is of the symbolic class.
fn list_installed() -> Arc<[FamilyInfo]> {
	let _span = tracing::debug_span!("font_family_listing").entered();
	let mono = with_trait(CTFontSymbolicTraits::TraitMonoSpace.0);
	// A family with one symbolic face (Hoefler Text's ornaments) is not one.
	let symbolic = with_trait(CTFontStylisticClass::ClassSymbolic.0);
	let families = families_now();
	let Some((_, names)) = families.as_ref() else {
		return Arc::from([]);
	};
	names
		.iter()
		.filter(|(_, name)| !name.starts_with('.') && *name != "LastResort")
		.map(|(key, name)| FamilyInfo {
			name:         name.clone(),
			display_name: None,
			mono:         mono.contains(key),
			symbol:       symbolic.contains(key) && symbolic_face(name),
			registered:   false,
		})
		.collect()
}

/// The [`family_key`]s of the installed families with a face whose symbolic
/// traits include `bits`: one query for those faces, far cheaper than
/// reading every face's traits.
fn with_trait(bits: u32) -> HashSet<String> {
	// SAFETY: reading immutable CoreText and CoreFoundation constants.
	let (family_attr, traits_attr, symbolic, callbacks) = unsafe {
		(
			kCTFontFamilyNameAttribute,
			kCTFontTraitsAttribute,
			kCTFontSymbolicTrait,
			&raw const kCFTypeSetCallBacks,
		)
	};
	let bits = CFNumber::new_i64(i64::from(bits));
	let traits = CFDictionary::<CFString, CFNumber>::from_slices(&[symbolic], &[&bits]);
	let traits: &CFType = &traits;
	let attributes = CFDictionary::<CFString, CFType>::from_slices(&[traits_attr], &[traits]);
	// SAFETY: the dictionary maps CFString attribute names to CF values.
	let descriptor = unsafe { CTFontDescriptor::with_attributes(attributes.as_opaque()) };
	let mut keys = [ptr::from_ref(traits_attr).cast::<c_void>()];
	// SAFETY: `keys` holds one live CFString for the call; the callbacks
	// retain it.
	let mandatory = unsafe { CFSet::new(None, keys.as_mut_ptr(), 1, callbacks) };
	// SAFETY: plain CoreText query; the set names the attribute matched.
	let Some(found) = (unsafe { descriptor.matching_font_descriptors(mandatory.as_deref()) }) else {
		return HashSet::default();
	};
	// SAFETY: the array holds only font descriptors.
	let found = unsafe { found.cast_unchecked::<CTFontDescriptor>() };
	found
		.iter()
		.filter_map(|descriptor| {
			// SAFETY: plain getter on a live descriptor.
			let name = unsafe { descriptor.attribute(family_attr) }?;
			Some(family_key(&name.downcast_ref::<CFString>()?.to_string()))
		})
		.collect()
}

/// Whether family `name`'s regular face is of the symbolic class (pictures,
/// not letters: Webdings, Zapf Dingbats, Apple Color Emoji).
fn symbolic_face(name: &str) -> bool {
	let name = CFString::from_str(name);
	// SAFETY: a null matrix selects the identity transform.
	let font = unsafe { CTFont::with_name(&name, BASE_SIZE, ptr::null()) };
	// SAFETY: plain getter on a live font.
	let traits = unsafe { font.symbolic_traits() }.0;
	traits & CTFontSymbolicTraits::ClassMaskTrait.0 == CTFontStylisticClass::ClassSymbolic.0
}

/// CoreText's best match for family `name` at a CSS weight and style, which
/// may be a substitute from another family.
fn descriptor_font(name: &str, weight: f32, italic: bool) -> CFRetained<CTFont> {
	let weight_value = CFNumber::new_f64(ns_weight(weight));
	let italic_value = CFNumber::new_i64(i64::from(CTFontSymbolicTraits::TraitItalic.0));
	// SAFETY: reading immutable CoreText constants.
	let (weight_key, symbolic_key, traits_key, family_attr) = unsafe {
		(kCTFontWeightTrait, kCTFontSymbolicTrait, kCTFontTraitsAttribute, kCTFontFamilyNameAttribute)
	};
	let traits = if italic {
		CFDictionary::<CFString, CFNumber>::from_slices(&[weight_key, symbolic_key], &[
			&*weight_value,
			&*italic_value,
		])
	} else {
		CFDictionary::<CFString, CFNumber>::from_slices(&[weight_key], &[&*weight_value])
	};
	let family = CFString::from_str(name);
	let traits_value: &CFType = &traits;
	let family_value: &CFType = &family;
	let attributes = CFDictionary::<CFString, CFType>::from_slices(&[traits_key, family_attr], &[
		traits_value,
		family_value,
	]);
	// SAFETY: the dictionary maps CFString attribute names to CF values.
	let descriptor = unsafe { CTFontDescriptor::with_attributes(attributes.as_opaque()) };
	// SAFETY: a null matrix selects the identity transform.
	unsafe { CTFont::with_font_descriptor(&descriptor, BASE_SIZE, ptr::null()) }
}

/// Whether the font is an italic/oblique face.
pub fn is_italic(font: &CTFont) -> bool {
	// SAFETY: plain getter on a live font.
	unsafe { font.symbolic_traits() }.contains(CTFontSymbolicTraits::TraitItalic)
}

/// Whether the font draws color glyphs (Apple Color Emoji).
pub fn is_color(font: &CTFont) -> bool {
	// SAFETY: plain getter on a live font.
	unsafe { font.symbolic_traits() }.contains(CTFontSymbolicTraits::TraitColorGlyphs)
}

/// PostScript name, the identity of a CoreText face.
pub fn postscript_name(font: &CTFont) -> String {
	// SAFETY: plain getter on a live font.
	unsafe { font.post_script_name() }.to_string()
}

/// CoreText's cascade pick for `text` when `font` lacks it
/// (`CTFontCreateForString`).
pub fn for_string(font: &CTFont, text: &str) -> CFRetained<CTFont> {
	let string = CFString::from_str(text);
	let range = CFRange::new(0, string.length());
	// SAFETY: the range covers exactly the string.
	unsafe { font.for_string(&string, range) }
}

/// Tables that only carry glyph images or outlines; shaping never needs them
/// and some (sbix, CFF, `PingFang`'s `hvgl`) are tens of megabytes for system
/// fallback fonts. `gvar` (most of the system UI font) moves the points of
/// `glyf` outlines: no reader uses it without them.
const HEAVY_TABLES: [&[u8; 4]; 14] = [
	b"glyf", b"loca", b"gvar", b"CFF ", b"CFF2", b"sbix", b"CBDT", b"CBLC", b"EBDT", b"EBLC",
	b"SVG ", b"COLR", b"CPAL", b"hvgl",
];

/// Tables a glyph reader without CoreText draws glyphs from (stencil-svg:
/// outlines, SVG documents, color bitmaps). Apple's `hvgl` outlines, the only
/// ones `PingFang` carries on recent macOS, are not among them.
const GLYPH_TABLES: [&[u8; 4]; 6] = [b"glyf", b"CFF ", b"CFF2", b"sbix", b"CBDT", b"SVG "];

/// Which of a CoreText font's tables [`sfnt_from_tables`] copies.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tables {
	/// All but [`HEAVY_TABLES`]: what shaping and metrics read.
	Shaping,
	/// Every table, glyph outlines and images included.
	All,
}

/// Rebuilds an in-memory sfnt from the font's tables, the `which` ones (like
/// Skia's `SkTypeface_Mac::onOpenStream`).
pub fn sfnt_from_tables(font: &CTFont, which: Tables) -> Vec<u8> {
	let tags = table_tags(font);
	if tags.is_empty() {
		return Vec::new();
	}
	let mut tables: Vec<(u32, CFRetained<CFData>)> = Vec::new();
	for tag in tags {
		if which == Tables::Shaping
			&& HEAVY_TABLES
				.iter()
				.any(|heavy| u32::from_be_bytes(**heavy) == tag)
		{
			continue;
		}
		// SAFETY: plain table copy on a live font.
		if let Some(data) = unsafe { font.table(tag, CTFontTableOptions::NoOptions) } {
			tables.push((tag, data));
		}
	}
	tables.sort_unstable_by_key(|table| table.0);
	let count = tables.len();
	// Allocated once at its final size: grown table by table, a buffer
	// doubles past a large table and keeps the spare half.
	let size = tables
		.iter()
		.fold(12 + 16 * count, |size, (_, data)| size + data.len().next_multiple_of(4));
	let mut out = Vec::with_capacity(size);
	let mut search = 1usize;
	let mut selector = 0u16;
	while search * 2 <= count {
		search *= 2;
		selector += 1;
	}
	out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
	out.extend_from_slice(&(count as u16).to_be_bytes());
	out.extend_from_slice(&((search * 16) as u16).to_be_bytes());
	out.extend_from_slice(&selector.to_be_bytes());
	out.extend_from_slice(&((count.saturating_sub(search)) as u16 * 16).to_be_bytes());
	let mut offset = 12 + 16 * count;
	for (tag, data) in &tables {
		out.extend_from_slice(&tag.to_be_bytes());
		out.extend_from_slice(&0u32.to_be_bytes());
		out.extend_from_slice(&(offset as u32).to_be_bytes());
		out.extend_from_slice(&(data.len() as u32).to_be_bytes());
		offset += data.len().next_multiple_of(4);
	}
	for (_, data) in &tables {
		// SAFETY: the table data is immutable and outlives this copy.
		out.extend_from_slice(unsafe { data.as_bytes_unchecked() });
		out.resize(out.len().next_multiple_of(4), 0);
	}
	out
}

/// The tags of `font`'s tables.
fn table_tags(font: &CTFont) -> SmallVec<[u32; 32]> {
	// SAFETY: plain getter on a live font.
	let Some(tags) = (unsafe { font.available_tables(CTFontTableOptions::NoOptions) }) else {
		return SmallVec::new();
	};
	(0..tags.count())
		// SAFETY: the array holds `count()` unboxed table tags.
		.map(|index| unsafe { tags.value_at_index(index) } as usize as u32)
		.collect()
}

/// Whether `font` carries glyphs in [`GLYPH_TABLES`].
fn has_glyph_tables(font: &CTFont) -> bool {
	table_tags(font).into_iter().any(|tag| {
		GLYPH_TABLES
			.iter()
			.any(|glyphs| u32::from_be_bytes(**glyphs) == tag)
	})
}

/// Whether `font` maps `ch` (`CTFontGetGlyphsForCharacters`).
fn maps(font: &CTFont, ch: char) -> bool {
	let mut units = [0u16; char::MAX_LEN_UTF16];
	let units = ch.encode_utf16(&mut units);
	let mut glyphs = [0u16; 2];
	// SAFETY: `units.len()` UTF-16 units and as many glyph slots, both live for
	// the call.
	unsafe {
		font.glyphs_for_characters(
			NonNull::from(&*units).cast(),
			NonNull::from(&mut glyphs).cast(),
			units.len() as isize,
		)
	}
}

/// CoreText objects of a face at the base size (system faces always; data
/// faces lazily).
#[derive(Default)]
pub struct FaceHandle {
	/// CoreText font at the base size.
	ct:              Option<Cf<CTFont>>,
	/// Whether this face needs CoreText rather than an sfnt outline reader.
	native_outlines: Option<bool>,
}

impl FaceHandle {
	/// CoreText font at the base size, created from `data` on first use.
	fn base(&mut self, data: &FaceData, index: u32) -> Option<&CTFont> {
		if self.ct.is_none() {
			let shared = shared_font_data(data);
			let bytes: &CFData = (*shared).as_ref();
			if data.starts_with(b"ttcf") {
				// SAFETY: the input is a live Core Foundation byte buffer.
				let descriptors = unsafe { CTFontManagerCreateFontDescriptorsFromData(bytes) };
				// SAFETY: the API returns an array of font descriptors.
				let descriptors = unsafe { descriptors.cast_unchecked::<CTFontDescriptor>() };
				let descriptor = descriptors.get(index as usize)?;
				// SAFETY: the descriptor came from CoreText; the font matrix is
				// absent.
				self.ct = Some(Cf(unsafe {
					CTFont::with_font_descriptor(&descriptor, BASE_SIZE, ptr::null())
				}));
			} else {
				let provider = CGDataProvider::with_cf_data(Some(bytes))?;
				let cg = CGFont::with_data_provider(&provider)?;
				self.ct = Some(Cf(ctfont_from_cgfont(&cg)));
			}
		}
		self.ct.as_deref()
	}

	/// Creates the varied, sized font for a face with no standard outline
	/// table, such as a system face using Apple's `hvgl` table.
	pub fn native_outline_font(
		&mut self,
		data: &FaceData,
		index: u32,
		size: f32,
		variations: &[(Tag, f32)],
	) -> Option<CFRetained<CTFont>> {
		const STANDARD: [&[u8; 4]; 3] = [b"glyf", b"CFF ", b"CFF2"];
		let native = if let Some(native) = self.native_outlines {
			native
		} else {
			// Registered fonts already have their full tables. System
			// faces omit heavy tables from the shaping sfnt.
			let standard = FontRef::from_index(data, index).is_ok_and(|font| {
				STANDARD
					.iter()
					.any(|tag| font.table_data(Tag::new(tag)).is_some())
			});
			let native = !standard
				&& self.base(data, index).is_some_and(|font| {
					!table_tags(font).into_iter().any(|tag| {
						STANDARD
							.iter()
							.any(|kind| u32::from_be_bytes(**kind) == tag)
					})
				});
			self.native_outlines = Some(native);
			native
		};
		if !native {
			return None;
		}
		Some(derive(self.base(data, index)?, f64::from(size), None, variations))
	}

	/// The face's sfnt with every table, for a face whose `data` lacks its
	/// glyph outlines (a system face, [`Tables::Shaping`]).
	pub fn outlines(&mut self, data: &FaceData) -> Option<Vec<u8>> {
		self
			.base(data, 0)
			.map(|font| sfnt_from_tables(font, Tables::All))
	}

	/// Whether the face carries glyphs a reader without CoreText draws
	/// ([`GLYPH_TABLES`]).
	pub fn has_glyph_tables(&mut self, data: &FaceData, index: u32) -> bool {
		self.base(data, index).is_some_and(has_glyph_tables)
	}
}

/// Streams an untransformed, y-up CoreText glyph outline into `pen`.
pub fn native_outline_glyph<P: skrifa::outline::OutlinePen>(
	font: &CTFont,
	glyph: u16,
	pen: &mut P,
) {
	unsafe extern "C-unwind" fn apply<P: skrifa::outline::OutlinePen>(
		info: *mut c_void,
		element: NonNull<CGPathElement>,
	) {
		// SAFETY: `CGPathApply` passes the live pen pointer and a path
		// element valid for this call. Each element type specifies its point
		// count.
		unsafe {
			let pen = &mut *info.cast::<P>();
			let element = element.as_ref();
			let point = |index| {
				let p = *element.points.as_ptr().add(index);
				(p.x as f32, p.y as f32)
			};
			match element.r#type {
				CGPathElementType::MoveToPoint => {
					let (x, y) = point(0);
					pen.move_to(x, y);
				},
				CGPathElementType::AddLineToPoint => {
					let (x, y) = point(0);
					pen.line_to(x, y);
				},
				CGPathElementType::AddQuadCurveToPoint => {
					let (cx, cy) = point(0);
					let (x, y) = point(1);
					pen.quad_to(cx, cy, x, y);
				},
				CGPathElementType::AddCurveToPoint => {
					let (ax, ay) = point(0);
					let (bx, by) = point(1);
					let (x, y) = point(2);
					pen.curve_to(ax, ay, bx, by, x, y);
				},
				CGPathElementType::CloseSubpath => pen.close(),
				_ => {},
			}
		}
	}

	// SAFETY: a null matrix selects the identity transform. CoreText returns
	// no path for an out-of-range glyph or one without a scalable outline.
	if let Some(path) = unsafe { font.path_for_glyph(glyph, ptr::null()) } {
		// SAFETY: `apply` receives the live pen pointer only during this call.
		unsafe { CGPath::apply(Some(&path), ptr::from_mut(pen).cast(), Some(apply::<P>)) };
	}
}

/// CoreText font of a sized font, created on first raster.
#[derive(Default)]
pub struct SizedHandle(Option<Cf<CTFont>>);

/// Installed family `name` (or [`SYSTEM_UI`] / [`SYSTEM_MONO`]) at CSS
/// `weight` and style as a face, plus whether italic must be synthesized
/// because the family has no italic member.
pub fn system(
	fonts: &mut FontSystem,
	name: &str,
	weight: f32,
	italic: bool,
	width: f32,
) -> Option<(FaceId, bool)> {
	let font = match name {
		SYSTEM_UI => system_ui_font(),
		SYSTEM_MONO => system_ui_font()
			.and_then(|font| with_traits(&font, CTFontSymbolicTraits::TraitMonoSpace))
			.or_else(|| family_font("Menlo", weight, false, width)),
		_ => family_font(name, weight, italic, width),
	}?;
	let (font, synthetic) = if italic && !is_italic(&font) {
		match with_traits(&font, CTFontSymbolicTraits::TraitItalic) {
			Some(italic_font) if is_italic(&italic_font) => (italic_font, false),
			_ => (font, true),
		}
	} else {
		(font, false)
	};
	system_face(fonts, font).map(|face| (face, synthetic))
}

/// System faces' [`Tables::Shaping`] sfnts by PostScript name, shared by
/// every [`FontSystem`].
static SHAPING_BY_NAME: SharedFaces<String> = SharedFaces::new();

/// System faces' [`Tables::Shaping`] sfnts by length and hash: the instances
/// of a variable font (`.SFNS-Regular`, `.SFNS-Bold`) have names of their own
/// but the same tables.
static SHAPING_BY_CONTENT: SharedFaces<(usize, u64)> = SharedFaces::new();

/// The [`Tables::Shaping`] sfnt of `font`, named `postscript`, built once
/// for every [`FontSystem`] and font instance with the same tables.
fn shaping_sfnt(font: &CTFont, postscript: &str) -> FaceData {
	if let Some(data) = SHAPING_BY_NAME.get(postscript) {
		return data;
	}
	let data = FaceData::from(sfnt_from_tables(font, Tables::Shaping));
	let mut hasher = stencil_hash::hasher();
	hasher.write(&data);
	let data = SHAPING_BY_CONTENT.share((data.len(), hasher.finish()), data);
	SHAPING_BY_NAME.share(postscript.to_owned(), data)
}

/// Face for a CoreText font, deduplicated by PostScript name.
fn system_face(fonts: &mut FontSystem, font: CFRetained<CTFont>) -> Option<FaceId> {
	let postscript = postscript_name(&font);
	if let Some(&id) = fonts.by_postscript.get(&postscript) {
		return Some(id);
	}
	let _span = tracing::debug_span!("font_load", family = %postscript).entered();
	let data = shaping_sfnt(&font, &postscript);
	let italic = is_italic(&font);
	let color = is_color(&font);
	let apple_ui = postscript.starts_with('.');
	let handle = FaceHandle { ct: Some(Cf(font)), ..FaceHandle::default() };
	let face = Face::new(data, 0, None, italic, apple_ui, Some(color), handle)
		.map_err(|error| {
			tracing::warn!(family = %postscript, error = %error, "cannot parse CoreText font");
		})
		.ok()?;
	let id = fonts.push_face(face);
	tracing::debug!(id, family = %postscript, "fallback font loaded");
	fonts.by_postscript.insert(postscript, id);
	Some(id)
}

/// CoreText cascade pick (`CTFontCreateForString`) for `ch` in
/// `presentation` after `primary`, when it maps `ch`. A presentation other
/// than `ch`'s default goes to CoreText as the variation selector that asks
/// for it, which its cascade honors (VS16 hearts and keycap digits from
/// Apple Color Emoji, VS15 emoji from a text font that has them). The pick
/// draws at CSS `weight` ([`cascade_base`], [`at_weight`]).
pub fn fallback(
	fonts: &mut FontSystem,
	primary: FaceId,
	ch: char,
	presentation: Presentation,
	weight: u16,
) -> Option<FaceId> {
	let (base, reweigh) = cascade_base(&mut fonts.faces[primary as usize], weight)?;
	let selector = match presentation {
		Presentation::Emoji if !emoji_presentation(ch) => Some('\u{FE0F}'),
		Presentation::Text if emoji_presentation(ch) => Some('\u{FE0E}'),
		_ => None,
	};
	let mut utf8 = [0u8; 2 * char::MAX_LEN_UTF8];
	let mut len = ch.encode_utf8(&mut utf8).len();
	if let Some(selector) = selector {
		len += selector.encode_utf8(&mut utf8[len..]).len();
	}
	let mut font = for_string(&base, str::from_utf8(&utf8[..len]).ok()?);
	if reweigh && let Some(weighted) = at_weight(&font, weight, |font| maps(font, ch)) {
		font = weighted;
	}
	face_mapping(fonts, font, primary, ch)
}

/// The font CoreText's cascade for text of CSS `weight` in `face` starts
/// from, and whether its picks need matching to that weight ([`at_weight`]):
/// not when it is the weight `face` draws by itself, where the cascade's
/// choice stands (`Hiragino Sans` W3 for regular Japanese). A variable face
/// is moved to `weight` first, which the system UI font's cascade follows
/// into the families it hides from lookups by name.
fn cascade_base(face: &mut Face, weight: u16) -> Option<(CFRetained<CTFont>, bool)> {
	let own = FontRef::from_index(&face.data, face.index)
		.ok()?
		.attributes()
		.weight
		.value();
	let weight = f32::from(weight);
	let position = face.wght_at(weight);
	let base = face.platform.base(&face.data, face.index)?;
	if own == weight {
		return Some((CFRetained::from(base), false));
	}
	let base = position.map_or_else(
		|| CFRetained::from(base),
		|position| derive(base, BASE_SIZE, None, &[(WGHT, position)]),
	);
	Some((base, true))
}

/// The face CSS font matching picks at `weight` from the family of `font`, a
/// cascade's pick, when CoreText lists that family and the face `suits`, as
/// Blink matches its fallback font to the text's weight on macOS. Color
/// fonts have no weights.
fn at_weight(
	font: &CTFont,
	weight: u16,
	suits: impl FnOnce(&CTFont) -> bool,
) -> Option<CFRetained<CTFont>> {
	if is_color(font) {
		return None;
	}
	// SAFETY: plain getter on a live font.
	let family = unsafe { font.family_name() }.to_string();
	let member =
		matching_member(&family_key(&family), &family, f32::from(weight), is_italic(font), 100.0)?;
	// SAFETY: a null matrix selects the identity transform.
	let font = unsafe { CTFont::with_font_descriptor(&member, BASE_SIZE, ptr::null()) };
	suits(&font).then_some(font)
}

/// The first face of CoreText's cascade list from `primary` (the user's
/// preferred languages) that maps `ch` and carries [`GLYPH_TABLES`], for
/// consumers that draw glyphs from the font's own tables. When the cascade
/// maps `ch` only in faces CoreText alone draws (Simplified-only Han such as
/// 积 reaches just `PingFang`'s `hvgl` build; the Japanese face lacks it), the
/// installed faces that map `ch` in the language of the first such face
/// serve instead ([`matching_drawable`]). Faces that fail either test are
/// never loaded. The face found draws at CSS `weight`, as [`fallback`]'s.
pub fn drawable_fallback(
	fonts: &mut FontSystem,
	primary: FaceId,
	ch: char,
	weight: u16,
) -> Option<FaceId> {
	let (base, reweigh) = cascade_base(&mut fonts.faces[primary as usize], weight)?;
	let weight = reweigh.then_some(weight);
	// SAFETY: plain CoreText query; `None` selects the user's languages.
	let list = unsafe { base.default_cascade_list_for_languages(None) }?;
	// SAFETY: the array holds only font descriptors.
	let list = unsafe { list.cast_unchecked::<CTFontDescriptor>() };
	let mut languages = None;
	for descriptor in list.iter() {
		// SAFETY: a null matrix selects the identity transform.
		let font = unsafe { CTFont::with_font_descriptor(&descriptor, BASE_SIZE, ptr::null()) };
		if !maps(&font, ch) {
			continue;
		}
		if !has_glyph_tables(&font) {
			if languages.is_none() {
				// SAFETY: plain getter on a live font; reading an immutable
				// CoreText constant.
				languages = unsafe { font.attribute(kCTFontLanguagesAttribute) };
			}
			continue;
		}
		if let Some(found) = drawable_mapping(fonts, font, primary, ch, weight) {
			return Some(found);
		}
	}
	matching_drawable(fonts, primary, ch, weight, languages.as_deref())
}

/// [`face_mapping`] of `font`, which carries [`GLYPH_TABLES`], or of its
/// family's face at `weight` when that does too.
fn drawable_mapping(
	fonts: &mut FontSystem,
	font: CFRetained<CTFont>,
	primary: FaceId,
	ch: char,
	weight: Option<u16>,
) -> Option<FaceId> {
	let weighted = weight
		.and_then(|weight| at_weight(&font, weight, |font| maps(font, ch) && has_glyph_tables(font)));
	face_mapping(fonts, weighted.unwrap_or(font), primary, ch)
}

/// CoreText's best installed face for `ch` (in `languages`, a `CFArray` of
/// BCP 47 tags, when given), then every other installed face it matches,
/// in its order: the first that carries [`GLYPH_TABLES`] and maps `ch`, at
/// `weight` when given.
fn matching_drawable(
	fonts: &mut FontSystem,
	primary: FaceId,
	ch: char,
	weight: Option<u16>,
	languages: Option<&CFType>,
) -> Option<FaceId> {
	// SAFETY: reading immutable CoreText and CoreFoundation constants.
	let (charset_attr, languages_attr, callbacks) = unsafe {
		(kCTFontCharacterSetAttribute, kCTFontLanguagesAttribute, &raw const kCFTypeSetCallBacks)
	};
	let range = CFRange { location: ch as isize, length: 1 };
	// SAFETY: a range of one scalar value; the default allocator.
	let charset = unsafe { CFCharacterSet::with_characters_in_range(None, range) }?;
	let charset: &CFType = &charset;
	let count = 1 + usize::from(languages.is_some());
	let names = [charset_attr, languages_attr];
	let values = [charset, languages.unwrap_or(charset)];
	let attributes =
		CFDictionary::<CFString, CFType>::from_slices(&names[..count], &values[..count]);
	// SAFETY: the dictionary maps CFString attribute names to CF values.
	let descriptor = unsafe { CTFontDescriptor::with_attributes(attributes.as_opaque()) };
	let mut keys = names.map(|name| ptr::from_ref(name).cast::<c_void>());
	// SAFETY: `keys` holds `count` live CFStrings for the call; the callbacks
	// retain them.
	let mandatory = unsafe { CFSet::new(None, keys.as_mut_ptr(), count as isize, callbacks) };
	// SAFETY: plain CoreText queries; the set names the attributes matched.
	let best = unsafe { descriptor.matching_font_descriptor(mandatory.as_deref()) };
	// SAFETY: as above.
	let all = unsafe { descriptor.matching_font_descriptors(mandatory.as_deref()) };
	// SAFETY: the array holds only font descriptors.
	let all = all
		.as_deref()
		.map(|all| unsafe { all.cast_unchecked::<CTFontDescriptor>() });
	for descriptor in best
		.into_iter()
		.chain(all.into_iter().flat_map(|all| all.iter()))
	{
		// SAFETY: a null matrix selects the identity transform.
		let font = unsafe { CTFont::with_font_descriptor(&descriptor, BASE_SIZE, ptr::null()) };
		if maps(&font, ch)
			&& has_glyph_tables(&font)
			&& let Some(found) = drawable_mapping(fonts, font, primary, ch, weight)
		{
			return Some(found);
		}
	}
	None
}

/// `font` as a face other than `primary` that maps `ch`.
fn face_mapping(
	fonts: &mut FontSystem,
	font: CFRetained<CTFont>,
	primary: FaceId,
	ch: char,
) -> Option<FaceId> {
	let found = system_face(fonts, font)?;
	(found != primary && fonts.faces[found as usize].glyph(ch) != 0).then_some(found)
}

/// Glyph advances of one font instance at one size, in 16.16 px, from
/// CoreText like Skia on macOS (`CTFontGetAdvancesForGlyphs` at the text
/// size, unhinted).
pub struct Advances {
	/// CoreText font at the CSS size with the instance's variations.
	font:   Cf<CTFont>,
	/// Glyph → advance in 16.16 px.
	glyphs: HashMap<u32, i32>,
}

impl Advances {
	/// Advances of `font` (an instance of `face`) at `size` CSS px; `None`
	/// when CoreText cannot load the face.
	pub fn new(face: &mut Face, font: &FontInstance, size: f32) -> Option<Self> {
		let base = face.platform.base(&face.data, face.index)?;
		let font = derive(base, f64::from(size), None, &font.variations);
		Some(Self { font: Cf(font), glyphs: HashMap::default() })
	}

	/// harfrust callbacks reading these advances.
	pub const fn funcs<'a>(
		&'a mut self,
		_face: &'a Face,
		_font: &'a FontInstance,
	) -> AdvanceFuncs<'a> {
		AdvanceFuncs(self)
	}
}

/// [`Advances`] as harfrust font callbacks, converted to HarfBuzz positions
/// with Blink's truncating cast (`SkScalarToHarfBuzzPosition`).
pub struct AdvanceFuncs<'a>(&'a mut Advances);

impl FontFuncs for AdvanceFuncs<'_> {
	fn advance_width(&mut self, _builtin: &BuiltinFontFuncs, glyph: harfrust::GlyphId) -> i32 {
		let Advances { font, glyphs } = &mut *self.0;
		let id = glyph.to_u32();
		*glyphs.entry(id).or_insert_with(|| {
			let glyph = id as u16;
			let mut advance = CGSize::new(0.0, 0.0);
			// SAFETY: one glyph in, one advance out, both live for the call.
			unsafe {
				font.advances_for_glyphs(
					CTFontOrientation::Horizontal,
					NonNull::from(&glyph),
					ptr::from_mut(&mut advance),
					1,
				);
			}
			(advance.width as f32 * 65536.0) as i32
		})
	}
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use super::*;
	use crate::fonts::{Family, TextStyle};

	#[test]
	fn native_data_borrows_face_bytes_until_its_last_owner_drops() {
		let original = include_bytes!("../../../tests/fixtures/GeistVariable.ttf");
		let face = FaceData::from(original.to_vec());
		let weak = Arc::downgrade(&face.shared());
		let ptr = face.as_ptr();
		let native = shared_font_data(&face);
		drop(face);
		let bytes: &CFData = (*native).as_ref();
		assert_eq!(bytes.byte_ptr(), ptr);
		assert!(weak.upgrade().is_some());
		// SAFETY: the immutable NSData owns its shared slice, and `native`
		// keeps the NSData live throughout the comparison.
		assert_eq!(unsafe { bytes.as_bytes_unchecked() }, original.as_slice());
		drop(native);
		assert!(weak.upgrade().is_none());
	}

	/// Font systems share system faces' bytes, the named instances of a
	/// variable font (`Skia-Regular`, `Skia-Regular_Bold`) share them too,
	/// and the bytes go with the last face holding them.
	#[test]
	fn font_systems_share_system_face_bytes_until_the_last_drops() {
		let load = |fonts: &mut FontSystem, family: &str, weight: f32| {
			let (id, _) = system(fonts, family, weight, false, 100.0)?;
			let face = &fonts.faces[id as usize];
			let name = postscript_name(face.platform.ct.as_deref()?);
			Some((face.data.shared(), name))
		};
		let (mut first, mut second) = (FontSystem::new(), FontSystem::new());
		let (ui, _) = load(&mut first, SYSTEM_UI, 400.0).expect("the system UI font");
		assert!(Arc::ptr_eq(&ui, &load(&mut second, SYSTEM_UI, 400.0).unwrap().0));
		drop(ui);
		// Other tests hold the system UI font: release is checked on a family
		// none of them loads.
		let Some((regular, regular_name)) = load(&mut first, "Skia", 400.0) else {
			return;
		};
		let (bold, bold_name) = load(&mut second, "Skia", 700.0).unwrap();
		assert_ne!(regular_name, bold_name);
		assert!(Arc::ptr_eq(&regular, &bold));
		let freed = Arc::downgrade(&regular);
		drop((regular, bold, first));
		assert!(freed.upgrade().is_some(), "the second font system holds them");
		drop(second);
		assert!(freed.upgrade().is_none(), "freed with the last face");
	}

	/// A CJK fallback face holds only the tables shaping reads, in a buffer
	/// of exactly their size: `PingFang`'s `hvgl` outlines (56 MiB on recent
	/// macOS) stay with CoreText, which draws its glyphs.
	#[test]
	fn fallback_faces_copy_what_shaping_reads_into_a_fitted_buffer() {
		let Some(font) = family_font("PingFang SC", 400.0, false, 100.0) else {
			return;
		};
		let data = sfnt_from_tables(&font, Tables::Shaping);
		assert_eq!(data.len(), data.capacity(), "no spare half kept");
		let face = skrifa::FontRef::new(&data).expect("the copy parses");
		assert!(face.table_data(Tag::new(b"hvgl")).is_none());
		assert!(face.table_data(Tag::new(b"cmap")).is_some());
	}

	/// Han text falls back to a face of its own weight, though a variable
	/// primary face draws every weight. The system UI font's cascade may pick
	/// a family it hides from lookups by name, whose bold face stays out of
	/// reach: then its regular one serves.
	#[test]
	fn fallback_faces_follow_the_weight_of_the_text() {
		let mut fonts = FontSystem::new();
		let geist = include_bytes!("../../../tests/fixtures/GeistVariable.ttf");
		fonts
			.add_face_data("Geist", geist.to_vec(), (100.0, 900.0), false)
			.expect("the fixture registers");
		for families in [vec![Family::SystemUi], vec![Family::Named("Geist".to_owned())]] {
			let mut drawn = |weight: f32| {
				let style = TextStyle { weight, ..TextStyle::with_families(families.clone()) };
				let (_, face) = fonts.face_for_char(&style, '粗').expect("a Han face");
				trait_weight(face.platform.ct.as_deref().expect("a system face"))
			};
			let (light, regular, bold) = (drawn(300.0), drawn(400.0), drawn(700.0));
			assert!(light <= regular, "{families:?}: {light} under {regular}");
			assert!(regular < 600.0 && regular <= bold, "{families:?}: {bold} over {regular}");
			if families != [Family::SystemUi] {
				assert!(bold >= 600.0, "{families:?}: {bold}");
			}
		}
	}

	/// The system UI font's shaping copy leaves out its outline variations
	/// (`gvar`, most of the font), and its advances still vary by weight as
	/// the whole font's do.
	#[test]
	fn shaping_tables_keep_varied_advances() {
		use skrifa::MetadataProvider as _;
		let font = system_ui_font().expect("the system UI font");
		let whole = sfnt_from_tables(&font, Tables::All);
		let shaping = sfnt_from_tables(&font, Tables::Shaping);
		let face = skrifa::FontRef::new(&shaping).expect("the copy parses");
		assert!(face.table_data(Tag::new(b"gvar")).is_none());
		let advances = |data: &[u8], weight: f32| {
			let face = skrifa::FontRef::new(data).expect("the copy parses");
			assert!(face.table_data(Tag::new(b"HVAR")).is_some());
			let location = face.axes().location([("wght", weight)]);
			let metrics = face.glyph_metrics(skrifa::instance::Size::unscaled(), &location);
			(' '..='~')
				.map(|ch| metrics.advance_width(face.charmap().map(ch)?))
				.collect::<Vec<_>>()
		};
		assert_eq!(advances(&shaping, 700.0), advances(&whole, 700.0));
		assert_ne!(advances(&shaping, 700.0), advances(&shaping, 400.0));
	}

	/// A folder's font files registered for the process resolve by family
	/// and move [`installed_generation`], once; an empty or missing folder,
	/// and files that are not fonts, register nothing.
	#[test]
	fn registered_font_folders_resolve_their_families() {
		let key = family_key("DejaVu Sans");
		if installed_family(&key).is_some() {
			return;
		}
		let dir = std::env::temp_dir().join(format!("stencil-text-fonts-{}", std::process::id()));
		std::fs::create_dir_all(&dir).expect("temporary font folder");
		assert_eq!(register_font_folder(&dir.join("missing")), 0);
		assert_eq!(register_font_folder(&dir), 0);
		let fixture = Path::new("tests/fixtures/web/DejaVuSans-Fallback.ttf");
		std::fs::copy(fixture, dir.join("DejaVuSans-Fallback.ttf")).expect("copy the fixture");
		std::fs::write(dir.join("README.txt"), "not a font").expect("write a non-font file");
		let before = installed_generation();
		assert_eq!(register_font_folder(&dir), 1, "the font, not the text file");
		assert_ne!(installed_generation(), before);
		assert_eq!(installed_family(&key).as_deref(), Some("DejaVu Sans"));
		assert_eq!(register_font_folder(&dir), 0, "registered already");
		std::fs::remove_dir_all(&dir).expect("remove the temporary font folder");
	}
}
