//! DirectWrite backend: installed families from the system font collection
//! (both family models), their faces picked by CSS font matching
//! ([`match_face`]), and GDI family and PostScript names found through the
//! system font set; installed fonts refreshed in the background every
//! [`RECHECK`]; cascade fallback from DirectWrite's system fallback asked
//! like Blink asks it ([`fallback`]); face bytes mapped by DirectWrite's own
//! file loaders ([`files`]); and glyph rasterization with light hinting for
//! small unhinted faces ([`raster`]). Advances (the linear ones of
//! DirectWrite's natural measuring mode) and color glyphs come from the
//! font bytes, as in the portable backend ([`super::advances`],
//! [`super::color`]).
//!
//! Generic families (`system-ui`, `monospace`) resolve through
//! [`FontSystem::alias`] as they do with the portable backend; with none
//! registered, text draws with [`latin`].

mod fallback;
mod files;
mod raster;

use std::{
	ops::Deref,
	sync::{Arc, LazyLock, Once, OnceLock},
	time::{Duration, Instant},
};

use parking_lot::{Mutex, MutexGuard};
use smallvec::SmallVec;
use stencil_hash::{HashMap, HashSet};
use stencil_thread::{Builder, Qos, blocking};
use windows::Win32::Graphics::DirectWrite::{
	DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_AXIS_RANGE, DWRITE_FONT_AXIS_TAG_WIDTH,
	DWRITE_FONT_FAMILY_MODEL_TYPOGRAPHIC, DWRITE_FONT_PROPERTY, DWRITE_FONT_PROPERTY_ID,
	DWRITE_FONT_PROPERTY_ID_POSTSCRIPT_NAME, DWRITE_FONT_PROPERTY_ID_STRETCH,
	DWRITE_FONT_PROPERTY_ID_STYLE, DWRITE_FONT_PROPERTY_ID_WEIGHT,
	DWRITE_FONT_PROPERTY_ID_WIN32_FAMILY_NAME, DWRITE_FONT_SIMULATIONS_NONE,
	DWRITE_FONT_STYLE_NORMAL, DWriteCreateFactory, IDWriteFactory2, IDWriteFactory6, IDWriteFont,
	IDWriteFont1, IDWriteFont3, IDWriteFontCollection, IDWriteFontCollection1, IDWriteFontFace,
	IDWriteFontFaceReference, IDWriteFontFallback, IDWriteFontFamily, IDWriteFontFamily2,
	IDWriteFontFile, IDWriteFontFileLoader, IDWriteFontSet, IDWriteFontSet1,
	IDWriteLocalFontFileLoader, IDWriteLocalizedStrings,
};
use windows_core::{BOOL, HSTRING, Interface, PCWSTR, w};

pub use self::{
	fallback::fallback,
	raster::{SizedHandle, glyph_mask, rasterize, subpixel_mask},
};
use crate::fonts::{
	Face, FaceData, FaceId, FaceStyle, FamilyInfo, FontSystem, SYSTEM_MONO, SYSTEM_UI, family_key,
	match_face, pick_localized_name, width_percent,
};

/// A DirectWrite object kept across threads.
pub struct Com<T>(T);

impl<T> Deref for Com<T> {
	type Target = T;

	fn deref(&self) -> &T {
		&self.0
	}
}

// SAFETY: DirectWrite's factory and the objects it makes are free-threaded
// from Windows 10 on (Skia rasterizes through the same objects on several
// threads and serializes calls only on Windows 8.x, before
// `IDWriteFontFace4`); the Win32 bindings mark no interface `Send` or `Sync`.
// This holds for every `Com` impl below.
unsafe impl Send for Com<IDWriteFactory2> {}
// SAFETY: see above.
unsafe impl Sync for Com<IDWriteFactory2> {}
// SAFETY: see above.
unsafe impl Send for Com<IDWriteFontFallback> {}
// SAFETY: see above.
unsafe impl Sync for Com<IDWriteFontFallback> {}
// SAFETY: see above; ours ([`files::Memory`]) holds no state.
unsafe impl Send for Com<IDWriteFontFileLoader> {}
// SAFETY: see above.
unsafe impl Sync for Com<IDWriteFontFileLoader> {}
// SAFETY: see above.
unsafe impl Send for Com<IDWriteFontCollection> {}
// SAFETY: see above.
unsafe impl Sync for Com<IDWriteFontCollection> {}
// SAFETY: see above.
unsafe impl Send for Com<IDWriteFontFace> {}
// SAFETY: see above.
unsafe impl Sync for Com<IDWriteFontFace> {}

/// The process's DirectWrite objects.
struct DWrite {
	/// The shared factory: Windows 8.1's, with the system fallback and
	/// grayscale glyph analysis.
	factory:  Com<IDWriteFactory2>,
	/// The system's fallback cascade.
	fallback: Com<IDWriteFontFallback>,
	/// [`files::Memory`], registered with `factory`.
	memory:   Com<IDWriteFontFileLoader>,
}

impl DWrite {
	/// Creates the factory, its fallback and the registered faces' loader.
	fn new() -> windows_core::Result<Self> {
		// SAFETY: plain constructor.
		let factory: IDWriteFactory2 = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)? };
		// SAFETY: plain getter on a live factory.
		let fallback = unsafe { factory.GetSystemFontFallback()? };
		let memory: IDWriteFontFileLoader = files::Memory.into();
		// SAFETY: the loader stays registered (and alive) for the process.
		unsafe { factory.RegisterFontFileLoader(&memory)? };
		Ok(Self { factory: Com(factory), fallback: Com(fallback), memory: Com(memory) })
	}
}

/// DirectWrite, created on first use; `None` (no installed fonts, glyphs
/// drawn from their outlines) where the system lacks it.
fn dwrite() -> Option<&'static DWrite> {
	static DWRITE: LazyLock<Option<DWrite>> = LazyLock::new(|| {
		DWrite::new()
			.inspect_err(|error| tracing::error!(%error, "DirectWrite unavailable"))
			.ok()
	});
	DWRITE.as_ref()
}

/// How often [`installed_generation`] asks DirectWrite whether the installed
/// fonts changed.
const RECHECK: Duration = Duration::from_secs(1);

/// The installed fonts as of an [`installed_generation`].
struct Collection {
	/// DirectWrite's system font collection in the weight-stretch-style
	/// family model (Chrome's), replaced when fonts change.
	fonts:       Com<IDWriteFontCollection>,
	/// The same fonts in the typographic family model (Windows 10 1803),
	/// whose families some names only name: `Segoe UI Variable`, where the
	/// other model has `Segoe UI Variable Display` and `… Text`.
	typographic: Option<Com<IDWriteFontCollection>>,
	/// The same snapshot for GDI and PostScript names.
	set:         Option<IDWriteFontSet>,
	/// `fonts`' families by localized [`family_key`], then the typographic
	/// families of names `fonts` lacks.
	families:    HashMap<String, FamilyAt>,
	/// `fonts`' families with their localized name pairs, read once per
	/// DirectWrite collection snapshot.
	listed:      OnceLock<Vec<ListedFamily>>,
	/// Cached [`installed_families`] view for the last requested locale.
	listing:     Mutex<Option<(stencil_i18n::Locale, Arc<[FamilyInfo]>)>>,
}

/// Raw family metadata read from a DirectWrite collection snapshot before
/// resolving a locale-specific display name.
struct ListedFamily {
	name:      String,
	localized: Vec<(String, String)>,
	mono:      bool,
	symbol:    bool,
}

/// Where a family is: its collection and index there.
#[derive(Clone, Copy)]
struct FamilyAt {
	/// In [`Collection::typographic`], else [`Collection::fonts`].
	typographic: bool,
	/// Its index in the collection.
	index:       u32,
}

impl Collection {
	/// DirectWrite collections are snapshots: a different one means other
	/// fonts. Keep serving the old index until the new one is complete.
	fn updated(previous: Option<&Self>) -> Option<Self> {
		let factory = &dwrite()?.factory;
		let mut fonts = None;
		// SAFETY: the out pointer is a live local. Without forcing a check,
		// DirectWrite still sees changes through the font cache service.
		unsafe { factory.GetSystemFontCollection(&raw mut fonts, false) }
			.inspect_err(|error| tracing::warn!(%error, "system font collection unavailable"))
			.ok()?;
		let fonts = fonts?;
		if previous.is_some_and(|old| old.fonts.as_raw() == fonts.as_raw()) {
			return None;
		}
		let typographic = factory.cast::<IDWriteFactory6>().ok().and_then(|factory| {
			// SAFETY: plain getter on a live factory.
			unsafe { factory.GetSystemFontCollection(false, DWRITE_FONT_FAMILY_MODEL_TYPOGRAPHIC) }
				.ok()
				.map(|fonts| Com(fonts.into()))
		});
		Some(Self::index(fonts, typographic))
	}

	fn index(fonts: IDWriteFontCollection, typographic: Option<Com<IDWriteFontCollection>>) -> Self {
		let set = fonts
			.cast::<IDWriteFontCollection1>()
			.ok()
			.and_then(|fonts| {
				// SAFETY: plain getter on a live collection.
				unsafe { fonts.GetFontSet() }.ok()
			});
		let _span = tracing::debug_span!("font_discovery").entered();
		let start = Instant::now();
		let mut families = HashMap::default();
		list_families(&fonts, false, &mut families);
		if let Some(typographic) = &typographic {
			list_families(typographic, true, &mut families);
		}
		tracing::info!(count = families.len(), elapsed = ?start.elapsed(), "font database loaded");
		Self {
			fonts: Com(fonts),
			typographic,
			set,
			families,
			listed: OnceLock::new(),
			listing: Mutex::new(None),
		}
	}

	fn listing(&self, locale: &stencil_i18n::Locale) -> Arc<[FamilyInfo]> {
		if let Some((cached_locale, cached)) = self.listing.lock().as_ref()
			&& cached_locale == locale
		{
			return Arc::clone(cached);
		}
		let raw = self.listed.get_or_init(|| list_installed(&self.fonts));
		let built: Arc<[FamilyInfo]> = raw
			.iter()
			.map(|family| FamilyInfo {
				name:         family.name.clone(),
				display_name: pick_localized_name(
					family
						.localized
						.iter()
						.map(|(tag, name)| (tag.as_str(), name.as_str())),
					&family.name,
					locale,
				),
				mono:         family.mono,
				symbol:       family.symbol,
				registered:   false,
			})
			.collect();
		*self.listing.lock() = Some((locale.clone(), Arc::clone(&built)));
		built
	}

	fn family(&self, key: &str) -> Option<IDWriteFontFamily> {
		let at = *self.families.get(key)?;
		let fonts = if at.typographic {
			self.typographic.as_deref()?
		} else {
			&self.fonts
		};
		// SAFETY: an index the collection listed.
		unsafe { fonts.GetFontFamily(at.index) }.ok()
	}
}

/// Only publication is serialized. No DirectWrite call runs under this
/// lock, even when a font was installed during layout.
struct Catalog {
	current:    Option<Arc<Collection>>,
	generation: u64,
	/// Last completed check; `None` while a worker is checking.
	checked:    Option<Instant>,
}

impl Catalog {
	fn publish(&mut self, updated: Option<Collection>) {
		if let Some(collection) = updated {
			self.current = Some(Arc::new(collection));
			self.generation += 1;
		}
		self.checked = Some(Instant::now());
	}
}

static CATALOG: LazyLock<Mutex<Catalog>> = LazyLock::new(|| {
	Mutex::new(Catalog {
		current:    Collection::updated(None).map(Arc::new),
		generation: 0,
		checked:    Some(Instant::now()),
	})
});

fn catalog() -> MutexGuard<'static, Catalog> {
	let mut catalog = CATALOG.lock();
	if catalog
		.checked
		.is_some_and(|last| last.elapsed() >= RECHECK)
	{
		catalog.checked = None;
		let previous = catalog.current.clone();
		if let Err(error) = blocking::run(Qos::Utility, move || {
			let updated = Collection::updated(previous.as_deref());
			CATALOG.lock().publish(updated);
		}) {
			catalog.checked = Some(Instant::now());
			tracing::warn!(%error, "cannot check for newly installed fonts");
		}
	}
	catalog
}

fn collection() -> Option<Arc<Collection>> {
	catalog().current.clone()
}

/// Changes to the installed fonts, for retrying family lookups that missed.
pub fn installed_generation() -> u64 {
	catalog().generation
}

/// The installed families (those of the weight-stretch-style model, as
/// Chrome lists them), each once by its English name, with a localized
/// display name for the active locale when available, and whether each is
/// fixed-pitch.
pub fn installed_families(_fonts: &FontSystem) -> Arc<[FamilyInfo]> {
	let Some(collection) = collection() else {
		return Arc::from([]);
	};
	collection.listing(&stencil_i18n::active_locale())
}

/// Every family of `fonts` by its English name (its first one without) along
/// with non-English localized name pairs, fixed-pitch
/// (`IDWriteFont1::IsMonospacedFont`) and symbolic
/// (`IDWriteFont::IsSymbolFont`) as its first face is.
fn list_installed(fonts: &IDWriteFontCollection) -> Vec<ListedFamily> {
	let _span = tracing::debug_span!("font_family_listing").entered();
	// SAFETY: plain getter on a live collection.
	let count = unsafe { fonts.GetFontFamilyCount() };
	let mut seen = HashSet::default();
	let mut families = Vec::new();
	for index in 0..count {
		// SAFETY: `index` is below the family count.
		let Ok(family) = (unsafe { fonts.GetFontFamily(index) }) else {
			continue;
		};
		// SAFETY: plain getter on a live family.
		let Ok(names) = (unsafe { family.GetFamilyNames() }) else {
			continue;
		};
		let Some(name) = english(&names) else {
			continue;
		};
		// SAFETY: plain getter on a live family.
		let Ok(font) = (unsafe { family.GetFont(0) }) else {
			continue;
		};
		// SAFETY: plain getters on a live font.
		let (mono, symbol) = unsafe {
			(
				font
					.cast::<IDWriteFont1>()
					.is_ok_and(|font| font.IsMonospacedFont().as_bool()),
				font.IsSymbolFont().as_bool(),
			)
		};
		if seen.insert(family_key(&name)) {
			families.push(ListedFamily { name, localized: localized_pairs(&names), mono, symbol });
		}
	}
	tracing::debug!(count = families.len(), "font families listed");
	families
}

/// Non-English `(locale_tag, name)` entries from DirectWrite localized strings.
fn localized_pairs(strings: &IDWriteLocalizedStrings) -> Vec<(String, String)> {
	// SAFETY: plain getter on live strings.
	let count = unsafe { strings.GetCount() };
	let mut pairs = Vec::new();
	for index in 0..count {
		// SAFETY: `index` is below the count; each buffer holds the string and
		// its terminating NUL.
		unsafe {
			let Ok(loc_len) = strings.GetLocaleNameLength(index) else {
				continue;
			};
			let mut loc_buf = vec![0u16; loc_len as usize + 1];
			if strings.GetLocaleName(index, &mut loc_buf).is_err() {
				continue;
			}
			let locale = String::from_utf16_lossy(&loc_buf[..loc_len as usize]);
			let lower = locale.to_ascii_lowercase();
			if lower.is_empty() || lower == "en" || lower.starts_with("en-") {
				continue;
			}
			let Ok(len) = strings.GetStringLength(index) else {
				continue;
			};
			let mut buffer = vec![0u16; len as usize + 1];
			if strings.GetString(index, &mut buffer).is_err() {
				continue;
			}
			let name = String::from_utf16_lossy(&buffer[..len as usize]);
			if !name.trim().is_empty() {
				pairs.push((locale, name));
			}
		}
	}
	pairs
}

/// The `en-us` string of `strings`, else its first.
fn english(strings: &IDWriteLocalizedStrings) -> Option<String> {
	let mut index = 0;
	let mut exists = BOOL(0);
	// SAFETY: the out pointers are live locals.
	let found = unsafe { strings.FindLocaleName(w!("en-us"), &raw mut index, &raw mut exists) };
	let index = if found.is_ok() && exists.as_bool() {
		index
	} else {
		0
	};
	// SAFETY: `index` is a listed string's or 0, checked by the getters; the
	// buffer holds the string and its terminating NUL.
	unsafe {
		let len = strings.GetStringLength(index).ok()? as usize;
		let mut buffer = vec![0u16; len + 1];
		strings.GetString(index, &mut buffer).ok()?;
		Some(String::from_utf16_lossy(&buffer[..len]))
	}
}

/// Adds every family of `fonts` (the typographic collection or not) to
/// `families` under the [`family_key`] of each of its localized names, for
/// the keys no family listed before has. The name a family is listed by
/// ([`english`]) wins over another family's localized one.
fn list_families(
	fonts: &IDWriteFontCollection,
	typographic: bool,
	families: &mut HashMap<String, FamilyAt>,
) {
	// SAFETY: plain getter on a live collection.
	let count = unsafe { fonts.GetFontFamilyCount() };
	let mut aliases = Vec::new();
	for index in 0..count {
		// SAFETY: `index` is below the family count.
		let Ok(names) = (unsafe {
			fonts
				.GetFontFamily(index)
				.and_then(|family| family.GetFamilyNames())
		}) else {
			continue;
		};
		let at = FamilyAt { typographic, index };
		if let Some(name) = english(&names) {
			families.entry(family_key(&name)).or_insert(at);
		}
		aliases.extend(localized(&names).map(|name| (family_key(&name), at)));
	}
	for (key, at) in aliases {
		families.entry(key).or_insert(at);
	}
}

/// Every locale's string of `strings`.
fn localized(strings: &IDWriteLocalizedStrings) -> impl Iterator<Item = String> + '_ {
	// SAFETY: plain getter on live strings.
	let count = unsafe { strings.GetCount() };
	(0..count).filter_map(move |index| {
		// SAFETY: `index` is below the count; the buffer holds the string and
		// its terminating NUL.
		unsafe {
			let len = strings.GetStringLength(index).ok()? as usize;
			let mut buffer = vec![0u16; len + 1];
			strings.GetString(index, &mut buffer).ok()?;
			Some(String::from_utf16_lossy(&buffer[..len]))
		}
	})
}

/// Width range from the font set's metadata (Windows 10 1709, when
/// DirectWrite gained variable fonts). Opening a face to read `fvar`
/// instead builds DirectWrite's OpenType feature coverage cache for *every*
/// candidate, even the ones no text will ever draw with.
fn variable_width(set: &IDWriteFontSet1, index: u32) -> Option<(f32, f32)> {
	let mut ranges = [DWRITE_FONT_AXIS_RANGE::default(); 8];
	let mut count = 0;
	let mut extra;
	// SAFETY: the set checks the index, the out count is a live local and
	// the bindings pass the buffer's length alongside its pointer.
	let ranges = unsafe {
		match set.GetFontAxisRanges(index, &mut ranges, &raw mut count) {
			Ok(()) => &ranges[..count as usize],
			Err(_) if count as usize > ranges.len() => {
				extra = vec![DWRITE_FONT_AXIS_RANGE::default(); count as usize];
				set.GetFontAxisRanges(index, &mut extra, &raw mut count)
					.ok()?;
				&extra[..count as usize]
			},
			Err(_) => return None,
		}
	};
	let axis = ranges
		.iter()
		.find(|axis| axis.axisTag == DWRITE_FONT_AXIS_TAG_WIDTH)?;
	(axis.minValue < axis.maxValue).then_some((axis.minValue, axis.maxValue))
}

/// DirectWrite can return simulated styles in a family list that are not
/// in its backing font set. Use the reference, not the list index.
fn width_in_family(set: &IDWriteFontSet1, face: &IDWriteFontFaceReference) -> Option<(f32, f32)> {
	let mut index = 0;
	let mut exists = BOOL(0);
	// SAFETY: the reference is live and both out pointers are live locals.
	unsafe { set.FindFontFaceReference(face, &raw mut index, &raw mut exists) }.ok()?;
	if !exists.as_bool() {
		return None;
	}
	variable_width(set, index)
}

/// A reference gives shaping the file and face index without building a
/// native raster face.
fn face_reference(font: &IDWriteFont) -> Option<IDWriteFontFaceReference> {
	let font = font.cast::<IDWriteFont3>().ok()?;
	// SAFETY: plain getter on a live font.
	unsafe { font.GetFontFaceReference() }.ok()
}

type Candidate = (IDWriteFontFaceReference, FaceStyle);

type Candidates = SmallVec<[Candidate; 8]>;

/// Installed family `family`'s faces. DirectWrite's simulated faces are
/// left out: this crate synthesizes italic itself and bold never.
fn family_faces(family: &IDWriteFontFamily) -> Candidates {
	// SAFETY: plain getter on a live family.
	let count = unsafe { family.GetFontCount() };
	let set = family.cast::<IDWriteFontFamily2>().ok().and_then(|family| {
		// SAFETY: plain getter on a live family.
		unsafe { family.GetFontSet() }.ok()
	});
	(0..count)
		// SAFETY: `index` is below the font count; plain getters on a live font.
		.filter_map(|index| unsafe {
			let font = family.GetFont(index).ok()?;
			if font.GetSimulations() != DWRITE_FONT_SIMULATIONS_NONE {
				return None;
			}
			let face = face_reference(&font)?;
			let nominal = width_percent(font.GetStretch().0 as u16);
			let style = FaceStyle {
				weight: font.GetWeight().0 as f32,
				width:  set
					.as_ref()
					.and_then(|set| width_in_family(set, &face))
					.unwrap_or((nominal, nominal)),
				italic: font.GetStyle() != DWRITE_FONT_STYLE_NORMAL,
			};
			Some((face, style))
		})
		.collect()
}

/// The face CSS font matching picks among `faces`, mapped into `fonts`,
/// plus whether italic must be synthesized. Matching reads metadata only,
/// so a winner whose file cannot be read (deleted, on a drive gone offline)
/// gives way to the next best instead of losing the family.
fn pick(
	fonts: &mut FontSystem,
	mut faces: Candidates,
	weight: f32,
	italic: bool,
	width: f32,
) -> Option<(FaceId, bool)> {
	while let Some(((face, style), synthetic)) =
		match_face(&faces, |(_, style)| *style, weight, italic, width)
	{
		if let Some(id) = load(fonts, face.clone(), style.italic) {
			return Some((id, synthetic));
		}
		let failed = face.as_raw();
		faces.retain(|(face, _)| face.as_raw() != failed);
	}
	None
}

/// DirectWrite exposes weight, stretch and style as decimal strings in a
/// font set. None is longer than three digits.
fn number(set: &IDWriteFontSet, index: u32, property: DWRITE_FONT_PROPERTY_ID) -> Option<u16> {
	let mut values = None;
	let mut exists = BOOL(0);
	let mut digits = [0u16; 4];
	// SAFETY: both out pointers are live locals and the string getter
	// checks the index and buffer size.
	unsafe {
		set.GetPropertyValues3(index, property, &raw mut exists, &raw mut values)
			.ok()?;
		values?.GetString(0, &mut digits).ok()?;
	}
	let end = digits.iter().position(|&digit| digit == 0)?;
	Some(
		digits[..end]
			.iter()
			.fold(0, |value, &digit| value * 10 + (digit - u16::from(b'0'))),
	)
}

/// The installed faces whose GDI family name (`name` ID 1: `JetBrainsMono
/// NFM`, the short name Nerd Fonts give Windows; `… NFM Light` holds only
/// the Light faces), then those whose PostScript name is `name`, found
/// through the system font set (Windows 10). The family models list neither
/// name.
fn named_faces<'a>(fonts: &'a IDWriteFontSet, name: &str) -> impl Iterator<Item = Candidates> + 'a {
	let name = HSTRING::from(name);
	[DWRITE_FONT_PROPERTY_ID_WIN32_FAMILY_NAME, DWRITE_FONT_PROPERTY_ID_POSTSCRIPT_NAME]
		.into_iter()
		.filter_map(move |id| {
			let property = DWRITE_FONT_PROPERTY {
				propertyId:    id,
				propertyValue: PCWSTR(name.as_ptr()),
				localeName:    w!(""),
			};
			// SAFETY: the property's strings outlive the call; indices are
			// below the count.
			unsafe {
				let found = fonts.GetMatchingFonts2(&[property]).ok()?;
				let set = found.cast::<IDWriteFontSet1>().ok();
				let faces = (0..found.GetFontCount())
					.filter_map(|index| {
						let face = found.GetFontFaceReference(index).ok()?;
						if face.GetSimulations() != DWRITE_FONT_SIMULATIONS_NONE {
							return None;
						}
						let nominal =
							width_percent(number(&found, index, DWRITE_FONT_PROPERTY_ID_STRETCH)?);
						let style = FaceStyle {
							weight: f32::from(number(&found, index, DWRITE_FONT_PROPERTY_ID_WEIGHT)?),
							width:  set
								.as_ref()
								.and_then(|set| variable_width(set, index))
								.unwrap_or((nominal, nominal)),
							italic: number(&found, index, DWRITE_FONT_PROPERTY_ID_STYLE)? != 0,
						};
						Some((face, style))
					})
					.collect();
				Some(faces)
			}
		})
}

/// Installed family `name` at CSS `weight` and style, plus whether italic
/// must be synthesized; failing that, the faces whose GDI family name or
/// PostScript name it is ([`named_faces`]). The system UI and monospace keys
/// have no installed counterpart here: they resolve through
/// [`FontSystem::alias`].
pub fn system(
	fonts: &mut FontSystem,
	name: &str,
	weight: f32,
	italic: bool,
	width: f32,
) -> Option<(FaceId, bool)> {
	if name == SYSTEM_UI || name == SYSTEM_MONO {
		return None;
	}
	let collection = collection()?;
	let family = collection
		.family(&family_key(name))
		.map(|family| family_faces(&family));
	let named = collection.set.iter().flat_map(|set| named_faces(set, name));
	family
		.into_iter()
		.chain(named)
		.find_map(|faces| pick(fonts, faces, weight, italic, width))
}

/// Font file (loader identity, reference key) and face index: what a loaded
/// installed face is known by.
type FileKey = (usize, Box<[u8]>, u32);

/// The installed faces one [`FontSystem`] loaded, by [`FileKey`]: a
/// variable font's named instances and a face's simulated styles share one
/// face.
#[derive(Default)]
pub struct Installed {
	/// File and face index → loaded face.
	loaded: HashMap<FileKey, FaceId>,
}

impl Installed {
	/// No faces loaded yet; starts listing the installed families on a
	/// background thread (once per process), so the first lookup rarely
	/// waits for it.
	pub fn new() -> Self {
		static PREWARM: Once = Once::new();
		PREWARM.call_once(|| {
			if let Err(error) = Builder::new("font index", Qos::User).spawn(|| {
				LazyLock::force(&CATALOG);
			}) {
				tracing::warn!(error = %error, "cannot start font indexing worker");
			}
		});
		Self::default()
	}
}

/// Windows' UI font (`NONCLIENTMETRICS::lfMessageFont` on every Windows
/// Tern supports), Chrome's `system-ui` there.
const UI_FAMILY: &str = "Segoe UI";

/// An installed face drawing Latin text: [`UI_FAMILY`], else the face
/// DirectWrite's system fallback maps `a` to ([`fallback::latin`]). What
/// text draws with when nothing registered or aliased resolves, as the
/// portable backend's `latin` does.
pub fn latin(fonts: &mut FontSystem) -> Option<FaceId> {
	if let Some((id, _)) = system(fonts, UI_FAMILY, 400.0, false, 100.0)
		&& fonts.faces[id as usize].glyph('a') != 0
	{
		return Some(id);
	}
	fallback::latin(fonts)
}

/// Map only the winning face, once per file and index. Layout reads the
/// font bytes directly; only rasterization needs DirectWrite's native face.
fn load(fonts: &mut FontSystem, face: IDWriteFontFaceReference, italic: bool) -> Option<FaceId> {
	// SAFETY: plain getters on a live reference.
	let (file, index) = unsafe { (face.GetFontFile().ok()?, face.GetFontFaceIndex()) };
	let reference = files::FileRef::of(&file).ok()?;
	let (loader, key) = reference.id();
	let key = (loader, key, index);
	if let Some(&id) = fonts.installed.loaded.get(&key) {
		return Some(id);
	}
	let path = local_path(&file);
	let _span = tracing::debug_span!("font_load", path = %path, index).entered();
	let data = reference
		.map()
		.map_err(|error| tracing::warn!(path = %path, %error, "cannot read installed font"))
		.ok()?;
	let data: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(data);
	let handle = FaceHandle { base: Base::Installed(face), ..FaceHandle::default() };
	let face = Face::new(data.into(), index, None, italic, false, None, handle)
		.map_err(|error| tracing::warn!(path = %path, %error, "cannot parse installed font"))
		.ok()?;
	let id = fonts.push_face(face);
	tracing::debug!(id, path = %path, "installed font loaded");
	fonts.installed.loaded.insert(key, id);
	Some(id)
}

/// The path of `file` when the system's local loader reads it, for logs.
fn local_path(file: &IDWriteFontFile) -> String {
	// SAFETY: the key is valid while `file` is; the buffer holds the path and
	// its terminating NUL.
	let path = || unsafe {
		let loader: IDWriteLocalFontFileLoader = file.GetLoader().ok()?.cast().ok()?;
		let (mut key, mut size) = (std::ptr::null_mut(), 0);
		file.GetReferenceKey(&raw mut key, &raw mut size).ok()?;
		let len = loader.GetFilePathLengthFromKey(key, size).ok()? as usize;
		let mut buffer = vec![0u16; len + 1];
		loader.GetFilePathFromKey(key, size, &mut buffer).ok()?;
		Some(String::from_utf16_lossy(&buffer[..len]))
	};
	path().unwrap_or_default()
}

/// A face's DirectWrite face.
#[derive(Default)]
enum Base {
	/// A registered face's, made from its bytes on its first raster.
	#[default]
	Unmade,
	/// An installed face, made from its reference on the first raster.
	Installed(IDWriteFontFaceReference),
	/// The face at its default variation position.
	Made(Com<IDWriteFontFace>),
	/// DirectWrite rejects the bytes; glyphs fill their outlines instead.
	Rejected,
}

/// DirectWrite state shared by every size of a face.
#[derive(Default)]
pub struct FaceHandle {
	/// The DirectWrite face.
	base:         Base,
	/// A registered face's bytes as DirectWrite reads them; dropped after
	/// `base`.
	registration: Option<files::Registration>,
	/// Shared glyph styles for light hinting at small sizes.
	engine:       Option<skrifa::outline::Engine>,
}

impl FaceHandle {
	/// The DirectWrite face of the face with bytes `data` and collection
	/// `index`, made on first raster; `None` when DirectWrite is missing
	/// or rejects it. CSS matching and synthetic italic are this crate's.
	fn base(&mut self, data: &FaceData, index: u32) -> Option<&IDWriteFontFace> {
		let created = match &self.base {
			Base::Installed(reference) => {
				// SAFETY: the reference keeps the font file alive.
				unsafe { reference.CreateFontFaceWithSimulations(DWRITE_FONT_SIMULATIONS_NONE) }
					.map(Into::into)
			},
			Base::Unmade => register(data, index).map(|(face, registration)| {
				self.registration = Some(registration);
				face
			}),
			Base::Made(_) | Base::Rejected => return self.made(),
		};
		self.base = match created {
			Ok(face) => Base::Made(Com(face)),
			Err(error) => {
				tracing::warn!(%error, "DirectWrite rejects a font");
				Base::Rejected
			},
		};
		self.made()
	}

	fn made(&self) -> Option<&IDWriteFontFace> {
		match &self.base {
			Base::Made(face) => Some(face),
			_ => None,
		}
	}
}

/// A DirectWrite face over `data` (face `index`), read through
/// [`files::Memory`] under a new registration.
fn register(
	data: &FaceData,
	index: u32,
) -> windows_core::Result<(IDWriteFontFace, files::Registration)> {
	let dwrite = dwrite().ok_or(windows::Win32::Foundation::E_NOTIMPL)?;
	let registration = files::Registration::new(data.clone());
	let key: *const u64 = registration.key();
	// SAFETY: the key is the registration's 8 bytes, copied by DirectWrite;
	// the loader is registered with the factory. `Analyze`'s out pointers
	// are live locals.
	let face = unsafe {
		let file = dwrite.factory.CreateCustomFontFileReference(
			key.cast(),
			size_of::<u64>() as u32,
			&*dwrite.memory,
		)?;
		let (mut supported, mut file_kind, mut kind, mut faces) = Default::default();
		file.Analyze(&raw mut supported, &raw mut file_kind, Some(&raw mut kind), &raw mut faces)?;
		if !supported.as_bool() || index >= faces {
			return Err(windows::Win32::Foundation::E_INVALIDARG.into());
		}
		dwrite
			.factory
			.CreateFontFace(kind, &[Some(file)], index, DWRITE_FONT_SIMULATIONS_NONE)?
	};
	Ok((face, registration))
}

#[cfg(test)]
mod tests {
	use std::{path::Path, sync::Arc};

	use windows::Win32::Graphics::DirectWrite::{DWRITE_FONT_SIMULATIONS_NONE, IDWriteFactory3};
	use windows_core::{HSTRING, Interface};

	use super::{Catalog, Collection, dwrite, family_faces, named_faces, pick};
	use crate::fonts::{Family, FontSystem, TextStyle, family_key};

	/// A private DirectWrite collection, without changing the machine's fonts.
	fn snapshot(files: &[&str]) -> Collection {
		let factory: IDWriteFactory3 = dwrite().unwrap().factory.cast().unwrap();
		let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
		// SAFETY: the paths live through the calls, each fixture has a face at
		// index zero, and the factory and builder outlive their uses.
		let fonts = unsafe {
			let builder = factory.CreateFontSetBuilder().unwrap();
			for file in files {
				let path = HSTRING::from(dir.join(file).as_os_str());
				let face = factory
					.CreateFontFaceReference2(&path, None, 0, DWRITE_FONT_SIMULATIONS_NONE)
					.unwrap();
				builder.AddFontFaceReference2(&face).unwrap();
			}
			let set = builder.CreateFontSet().unwrap();
			factory.CreateFontCollectionFromFontSet(&set).unwrap()
		};
		Collection::index(fonts.into(), None)
	}

	#[test]
	fn newly_installed_family_and_face_names_replace_the_cached_listing_together() {
		let name = "Ioskeley Mono Term";
		let key = family_key(name);
		let before = Arc::new(snapshot(&["GeistVariable.ttf"]));
		let mut catalog =
			Catalog { current: Some(Arc::clone(&before)), generation: 0, checked: None };
		let en = stencil_i18n::Locale::EN;
		assert!(!before.listing(&en).iter().any(|family| family.name == name));
		assert!(before.family(&key).is_none());
		assert!(named_faces(before.set.as_ref().unwrap(), name).all(|faces| faces.is_empty()));

		catalog.publish(None);
		assert_eq!(catalog.generation, 0);
		catalog.publish(Some(snapshot(&["GeistVariable.ttf", "IoskeleyMonoTerm-Regular.ttf"])));
		assert_ne!(catalog.generation, 0, "family misses must be retried");
		let after = catalog.current.unwrap();
		assert!(after.listing(&en).iter().any(|family| family.name == name));
		let family = after.family(&key).unwrap();
		let mut fonts = FontSystem::new();
		let (id, _) = pick(&mut fonts, family_faces(&family), 400.0, false, 100.0).unwrap();
		let gdi = named_faces(after.set.as_ref().unwrap(), name)
			.find_map(|faces| pick(&mut fonts, faces, 400.0, true, 100.0));
		assert_eq!(gdi, Some((id, true)), "the regular face, italic synthesized");
		let face = &mut fonts.faces[id as usize];
		let glyph = face.glyph('A');
		assert_ne!(glyph, 0);
		let raster = face.platform.base(&face.data, face.index).unwrap();
		let mut drawn = 0;
		let code = u32::from('A');
		// SAFETY: one input code point and one writable glyph index.
		unsafe { raster.GetGlyphIndices(&raw const code, 1, &raw mut drawn) }.unwrap();
		assert_eq!(drawn, glyph, "the native raster face must agree with shaping");
	}

	/// With nothing registered or aliased, `system-ui` text draws with an
	/// installed face, and characters it lacks fall back from it (Hangul to
	/// Malgun Gothic): stencil-tex's fallback font system found no face and
	/// panicked on every formula with Hangul.
	#[test]
	fn unregistered_system_ui_draws_with_an_installed_face() {
		let mut fonts = FontSystem::new();
		let style = TextStyle::default();
		assert!(fonts.face_for_char(&style, 'a').is_some());
		assert!(fonts.drawable_face_for_char(&style, '가').is_some());
	}

	/// Text falls back to the face of its own weight, though the primary
	/// face has a single one: Hebrew from Segoe UI, then its bold face.
	#[test]
	fn fallback_faces_follow_the_weight_of_the_text() {
		use skrifa::MetadataProvider as _;
		let excalifont =
			Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/Excalifont-Regular.ttf");
		let mut fonts = FontSystem::new();
		fonts
			.add_face("Excalifont", &excalifont, (400.0, 400.0), false)
			.unwrap();
		let mut drawn = |weight: f32| {
			let families = vec![Family::Named("Excalifont".to_owned())];
			let style = TextStyle { weight, ..TextStyle::with_families(families) };
			let (_, face) = fonts.face_for_char(&style, 'א').unwrap();
			let font = skrifa::FontRef::from_index(&face.data, face.index).unwrap();
			font.attributes().weight.value()
		};
		assert_eq!([drawn(400.0), drawn(700.0)], [400.0, 700.0]);
	}

	#[test]
	fn installed_families_localize_under_zh_hans() {
		use stencil_i18n::{Locale, with_locale};

		let fonts = FontSystem::new();
		let english = with_locale(Locale::EN, || super::installed_families(&fonts));
		assert!(english.iter().all(|f| f.display_name.is_none()));
		let zh = with_locale(Locale::parse("zh-Hans").unwrap(), || super::installed_families(&fonts));
		if let Some(yahei) = zh.iter().find(|f| f.name == "Microsoft YaHei") {
			assert_eq!(yahei.display_name.as_deref(), Some("微软雅黑"));
		}
	}
}
