//! Cascade fallback through DirectWrite's system fallback
//! (`IDWriteFontFallback::MapCharacters`), asked like Blink asks it on
//! Windows (`font_cache_skia_win.cc`): from the primary face's family,
//! weight and slope, in a locale that settles what the character's script
//! leaves open (color or text emoji, the Han glyph forms of the user's
//! language).

use std::sync::LazyLock;

use skrifa::{MetadataProvider, attribute::Style, string::StringId};
use windows::Win32::{
	Globalization::GetUserDefaultLocaleName,
	Graphics::DirectWrite::{
		DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE, DWRITE_FONT_STYLE_ITALIC,
		DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STYLE_OBLIQUE, DWRITE_FONT_WEIGHT,
		DWRITE_FONT_WEIGHT_NORMAL, DWRITE_READING_DIRECTION, DWRITE_READING_DIRECTION_LEFT_TO_RIGHT,
		IDWriteNumberSubstitution, IDWriteTextAnalysisSource, IDWriteTextAnalysisSource_Impl,
	},
	System::SystemServices::LOCALE_NAME_MAX_LENGTH,
};
use windows_core::{HSTRING, OutRef, PCWSTR, implement};

use super::{collection, dwrite, face_reference, load};
use crate::fonts::{FaceId, FontSystem, Presentation, cjk_shared, emoji_presentation, font_name};

/// Blink's locale for color emoji fallback (`kColorEmojiLocale`).
const EMOJI_LOCALE: &str = "und-Zsye";
/// Blink's locale for text (monochrome) emoji fallback (`kMonoEmojiLocale`).
const TEXT_EMOJI_LOCALE: &str = "und-Zsym";
/// Blink's color emoji family on Windows (`AvailableColorEmojiFont`).
const EMOJI_FAMILY: &str = "Segoe UI Emoji";
/// Blink's text emoji family on Windows (`AvailableMonoEmojiFont`), which
/// its fallback table also names for the symbol and dingbat blocks.
const TEXT_EMOJI_FAMILY: &str = "Segoe UI Symbol";

/// The user's default locale (`GetUserDefaultLocaleName`), `en-US` when
/// Windows names none.
static USER_LOCALE: LazyLock<String> = LazyLock::new(|| {
	let mut name = [0u16; LOCALE_NAME_MAX_LENGTH as usize];
	// SAFETY: the buffer holds the longest locale name.
	let len = unsafe { GetUserDefaultLocaleName(&mut name) };
	// The count includes the terminating NUL.
	match usize::try_from(len) {
		Ok(len @ 2..) => String::from_utf16_lossy(&name[..len - 1]),
		_ => "en-US".to_owned(),
	}
});

/// The locale fallback for `ch` in `presentation` asks in: the emoji
/// locales for emoji presentation and for emoji-presentation characters
/// asked as text; for characters CJK fonts share, the app's locale when it is
/// Chinese, Japanese or Korean, else the user's system locale when it is CJK,
/// else Simplified Chinese (whatever font DirectWrite picks for Han without a
/// CJK locale is not settled); the user's system locale otherwise.
fn fallback_locale<'a>(
	ch: char,
	presentation: Presentation,
	app: &'a str,
	system: &'a str,
) -> &'a str {
	let is_cjk = |tag: &str| {
		["zh", "ja", "ko"]
			.iter()
			.any(|language| tag.split('-').next() == Some(language))
	};
	match presentation {
		Presentation::Emoji => EMOJI_LOCALE,
		Presentation::Text if emoji_presentation(ch) => TEXT_EMOJI_LOCALE,
		Presentation::Text if cjk_shared(ch) => {
			if is_cjk(app) {
				app
			} else if is_cjk(system) {
				system
			} else {
				"zh-Hans"
			}
		},
		Presentation::Text => system,
	}
}

/// One grapheme cluster and its locale, as `MapCharacters` reads text.
#[implement(IDWriteTextAnalysisSource)]
struct Cluster {
	/// UTF-16 text.
	text:   [u16; 4],
	/// UTF-16 units of `text` in use.
	len:    u32,
	/// NUL-terminated BCP 47 locale.
	locale: HSTRING,
}

impl IDWriteTextAnalysisSource_Impl for Cluster_Impl {
	fn GetTextAtPosition(
		&self,
		position: u32,
		text: *mut *mut u16,
		length: *mut u32,
	) -> windows_core::Result<()> {
		let rest = self.len.saturating_sub(position);
		let start = if rest == 0 {
			std::ptr::null()
		} else {
			self.text[position as usize..].as_ptr()
		};
		// SAFETY: DirectWrite passes writable out pointers; the text lives as
		// long as this source.
		unsafe {
			text.write(start.cast_mut());
			length.write(rest);
		}
		Ok(())
	}

	fn GetTextBeforePosition(
		&self,
		position: u32,
		text: *mut *mut u16,
		length: *mut u32,
	) -> windows_core::Result<()> {
		let before = if position > self.len { 0 } else { position };
		let start = if before == 0 {
			std::ptr::null()
		} else {
			self.text.as_ptr()
		};
		// SAFETY: as in `GetTextAtPosition`.
		unsafe {
			text.write(start.cast_mut());
			length.write(before);
		}
		Ok(())
	}

	fn GetParagraphReadingDirection(&self) -> DWRITE_READING_DIRECTION {
		DWRITE_READING_DIRECTION_LEFT_TO_RIGHT
	}

	fn GetLocaleName(
		&self,
		position: u32,
		length: *mut u32,
		locale: *mut *mut u16,
	) -> windows_core::Result<()> {
		// SAFETY: DirectWrite passes writable out pointers; the locale (NUL
		// terminated) lives as long as this source.
		unsafe {
			length.write(self.len.saturating_sub(position));
			locale.write(self.locale.as_ptr().cast_mut());
		}
		Ok(())
	}

	fn GetNumberSubstitution(
		&self,
		position: u32,
		length: *mut u32,
		substitution: OutRef<IDWriteNumberSubstitution>,
	) -> windows_core::Result<()> {
		// SAFETY: DirectWrite passes a writable out pointer.
		unsafe { length.write(self.len.saturating_sub(position)) };
		substitution.write(None)
	}
}

/// DirectWrite's system fallback for `ch` in `presentation` after `primary`,
/// when it maps `ch`. It is asked from the primary face's family and slope at
/// the text's CSS `weight` (so bold or italic text falls back to the fallback
/// family's bold or italic face), with the variation selector of a
/// presentation other than `ch`'s default after it and in the
/// [`fallback_locale`] Blink would use. Like Blink's own table, which it
/// consults first, emoji presentation takes [`EMOJI_FAMILY`] whenever that
/// maps `ch` (keycaps start with a digit every font has), and text that
/// DirectWrite gives a color face (Segoe UI Emoji for `❤`) takes
/// [`TEXT_EMOJI_FAMILY`] when that maps `ch`.
pub fn fallback(
	fonts: &mut FontSystem,
	primary: FaceId,
	ch: char,
	presentation: Presentation,
	weight: u16,
) -> Option<FaceId> {
	if presentation == Presentation::Emoji
		&& let Some(emoji) = family_face(fonts, EMOJI_FAMILY, ch, true)
		&& emoji != primary
	{
		return Some(emoji);
	}
	let found = map(fonts, primary, ch, presentation, weight)?;
	if presentation == Presentation::Text
		&& fonts.faces[found as usize].color
		&& let Some(text) = family_face(fonts, TEXT_EMOJI_FAMILY, ch, false)
	{
		return Some(text);
	}
	Some(found)
}

/// The regular face of installed family `family` when it maps `ch` with
/// color glyphs or without, as `color` asks.
fn family_face(fonts: &mut FontSystem, family: &str, ch: char, color: bool) -> Option<FaceId> {
	let (face, _) = super::system(fonts, family, 400.0, false, 100.0)?;
	let face_ref = &mut fonts.faces[face as usize];
	(face_ref.color == color && face_ref.glyph(ch) != 0).then_some(face)
}

/// The face DirectWrite's system fallback draws `a` with from no family,
/// regular and upright: what Latin text draws with when Segoe UI is missing.
pub fn latin(fonts: &mut FontSystem) -> Option<FaceId> {
	map_characters(
		fonts,
		&HSTRING::new(),
		DWRITE_FONT_WEIGHT_NORMAL,
		DWRITE_FONT_STYLE_NORMAL,
		'a',
		Presentation::Text,
	)
}

/// `MapCharacters`' face for `ch` in `presentation` (see [`fallback`]);
/// `None` unless it maps `ch` and is not `primary`.
fn map(
	fonts: &mut FontSystem,
	primary: FaceId,
	ch: char,
	presentation: Presentation,
	weight: u16,
) -> Option<FaceId> {
	let (family, style) = {
		let face = &fonts.faces[primary as usize];
		let font = skrifa::FontRef::from_index(&face.data, face.index).ok()?;
		let family = font_name(&font, [StringId::TYPOGRAPHIC_FAMILY_NAME, StringId::FAMILY_NAME]);
		let style = match font.attributes().style {
			Style::Normal => DWRITE_FONT_STYLE_NORMAL,
			Style::Italic => DWRITE_FONT_STYLE_ITALIC,
			Style::Oblique(_) => DWRITE_FONT_STYLE_OBLIQUE,
		};
		(HSTRING::from(family.unwrap_or_default()), style)
	};
	let weight = DWRITE_FONT_WEIGHT(i32::from(weight.clamp(1, 999)));
	map_characters(fonts, &family, weight, style, ch, presentation).filter(|&found| found != primary)
}

/// `MapCharacters`' face for `ch` in `presentation` from base family
/// `family` (empty: none) at `weight` and `style`, in its
/// [`fallback_locale`]; `None` unless it maps `ch`.
fn map_characters(
	fonts: &mut FontSystem,
	family: &HSTRING,
	weight: DWRITE_FONT_WEIGHT,
	style: DWRITE_FONT_STYLE,
	ch: char,
	presentation: Presentation,
) -> Option<FaceId> {
	let dwrite = dwrite()?;
	let selector = match presentation {
		Presentation::Emoji if !emoji_presentation(ch) => Some('\u{FE0F}'),
		Presentation::Text if emoji_presentation(ch) => Some('\u{FE0E}'),
		_ => None,
	};
	let mut text = [0u16; 2 * char::MAX_LEN_UTF16];
	let mut len = ch.encode_utf16(&mut text).len();
	if let Some(selector) = selector {
		len += selector.encode_utf16(&mut text[len..]).len();
	}
	// Faces found here outlive any `with_locale` scope, in the fallback cache
	// and in laid-out text.
	let app = stencil_i18n::process_locale();
	let locale = HSTRING::from(fallback_locale(ch, presentation, app.tag(), USER_LOCALE.as_str()));
	let source: IDWriteTextAnalysisSource = Cluster { text, len: len as u32, locale }.into();
	let collection = collection()?;
	let (mut mapped, mut font, mut scale) = (0, None, 0.0);
	// SAFETY: the out pointers are live locals; the source and collection
	// outlive the call.
	unsafe {
		dwrite.fallback.MapCharacters(
			&source,
			0,
			len as u32,
			&*collection.fonts,
			PCWSTR(family.as_ptr()),
			weight,
			style,
			DWRITE_FONT_STRETCH_NORMAL,
			&raw mut mapped,
			&raw mut font,
			&raw mut scale,
		)
	}
	.inspect_err(|error| tracing::warn!(%error, "font fallback failed"))
	.ok()?;
	let font = font?;
	// SAFETY: plain getters on a live font.
	let italic = unsafe { font.GetStyle() != DWRITE_FONT_STYLE_NORMAL };
	let found = load(fonts, face_reference(&font)?, italic)?;
	(fonts.faces[found as usize].glyph(ch) != 0).then_some(found)
}

#[cfg(test)]
mod tests {
	use super::{EMOJI_LOCALE, Presentation, TEXT_EMOJI_LOCALE, fallback_locale};

	#[test]
	fn fallback_locale_prefers_app_cjk_locale_over_system() {
		assert_eq!(fallback_locale('汉', Presentation::Text, "zh-Hans", "en-US"), "zh-Hans");
		assert_eq!(fallback_locale('漢', Presentation::Text, "zh-Hant", "zh-CN"), "zh-Hant");
		assert_eq!(fallback_locale('直', Presentation::Text, "ja", "zh-CN"), "ja");
		assert_eq!(fallback_locale('直', Presentation::Text, "ko", "en-US"), "ko");
		// English UI preserves the user's CJK system locale, else defaults to
		// zh-Hans.
		assert_eq!(fallback_locale('汉', Presentation::Text, "en", "ja-JP"), "ja-JP");
		assert_eq!(fallback_locale('汉', Presentation::Text, "en", "en-US"), "zh-Hans");
		// Non-CJK text and emoji keep existing rules.
		assert_eq!(fallback_locale('a', Presentation::Text, "zh-Hans", "en-US"), "en-US");
		assert_eq!(fallback_locale('😀', Presentation::Emoji, "zh-Hans", "ja-JP"), EMOJI_LOCALE);
		assert_eq!(fallback_locale('😀', Presentation::Text, "zh-Hans", "ja-JP"), TEXT_EMOJI_LOCALE);
	}
}
