//! What a native copy or cut of an editor's text puts on the clipboard
//! ([`super::edit`]): plain text for external apps and structured `RichText`
//! for another composer, with image bytes embedded in HTML.

use std::{fmt::Write as _, ops::Range, sync::Arc};

use serde::Serialize;
use serde_json::Value;
use stencil_encoding::base64::{Engine as _, STANDARD};
use stencil_image::{Format, Limits};
use stencil_input::Image;
use stencil_term::Surfaces;
use stencil_ui::ClipboardData;

use crate::{
	kinds::media::MAX_SIDE,
	view::{Attachment, AttachmentKind},
};

/// The MIME type of a structured omp clipboard payload.
pub const OMP_RICHTEXT_MIME: &str = "application/x-omp-richtext";

/// The same flavor under the platform's clipboard type name.
pub const OMP_RICHTEXT_FLAVOR: &str = if cfg!(target_vendor = "apple") {
	"sh.omp.richtext"
} else {
	OMP_RICHTEXT_MIME
};

/// What a native copy or cut puts on the clipboard ([`super::Edited::copy`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Copied {
	/// The selected text, as drawn.
	pub text:  String,
	/// The `decor` ranges the selection holds whole, in order.
	pub decor: Vec<CopiedDecor>,
}

/// A decoration wholly contained in the copied text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopiedDecor {
	/// The byte range in [`Copied::text`].
	pub range:     Range<usize>,
	/// The image blob, when one is available.
	pub blob:      Option<String>,
	/// The structured `RichText` atom.
	pub rich_atom: Option<Value>,
	/// External-app text in place of the displayed label.
	pub plain:     Option<String>,
}

impl CopiedDecor {
	/// Whether this decoration could stand for a legacy pasted-text card.
	pub const fn needs_attachment(&self) -> bool {
		self.blob.is_none() && self.rich_atom.is_none() && self.plain.is_none()
	}
}

impl Copied {
	/// Plain text, standing for nothing else.
	pub const fn text(text: String) -> Self {
		Self { text, decor: Vec::new() }
	}

	/// The clipboard's flavors. Older programs' decorations can still stand
	/// for images by blob ID or pasted text by the matching attachment label.
	pub fn clipboard(self, surfaces: &Surfaces, attachments: &[Attachment]) -> ClipboardData {
		let mut end = 0;
		let mut explicit = self
			.decor
			.iter()
			.filter(|d| d.rich_atom.is_some() || d.plain.is_some())
			.peekable();
		let parts: Vec<_> = self
			.decor
			.iter()
			.filter_map(|decor| {
				let range = &decor.range;
				let label = self.text.get(range.clone())?;
				if range.start < end || label.is_empty() {
					return None;
				}
				let atom = decor.rich_atom.as_ref();
				// Explicit projections take precedence over coincident legacy
				// styling.
				if atom.is_none() && decor.plain.is_none() {
					while explicit.peek().is_some_and(|d| d.range.end <= range.start) {
						explicit.next();
					}
					if explicit.peek().is_some_and(|d| d.range.start < range.end) {
						return None;
					}
				}
				let plain = decor.plain.as_deref().or_else(|| {
					if atom.is_some() {
						Some("")
					} else if decor.needs_attachment() {
						pasted(attachments, label)
					} else {
						None
					}
				});
				let blob = decor.blob.as_deref().or_else(|| {
					let atom = atom?;
					match atom.get("type")?.as_str()? {
						"image" | "video" => atom.get("blob")?.as_str(),
						_ => None,
					}
				});
				let image = blob.and_then(|id| picture(surfaces, id));
				if plain.is_none() && image.is_none() {
					return None;
				}
				end = range.end;
				Some(Part { range: range.clone(), atom, plain, image })
			})
			.collect();
		let rich = parts.iter().any(|part| part.atom.is_some());
		let html = (rich || parts.iter().any(|part| part.image.is_some()))
			.then(|| html(&self.text, &parts, surfaces));
		let custom = rich
			.then(|| (OMP_RICHTEXT_FLAVOR.to_owned(), rich_json(&self.text, &parts)))
			.into_iter()
			.collect();
		let alone = match parts.as_slice() {
			[part]
				if self.text[..part.range.start].trim().is_empty()
					&& self.text[part.range.end..].trim().is_empty() =>
			{
				part.image.as_ref().and_then(bitmap)
			},
			_ => None,
		};
		ClipboardData {
			text: alone.is_none().then(|| expand(self.text, &parts)),
			html,
			image: alone,
			custom,
			..ClipboardData::default()
		}
	}
}

/// A selected decoration with at least one clipboard representation.
struct Part<'a> {
	range: Range<usize>,
	atom:  Option<&'a Value>,
	plain: Option<&'a str>,
	image: Option<Shown<'a>>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum WirePart<'a> {
	Text(&'a str),
	Atom(&'a Value),
}

#[derive(Serialize)]
struct Wire<'a> {
	v:     u8,
	parts: Vec<WirePart<'a>>,
}

fn rich_json(text: &str, parts: &[Part<'_>]) -> Vec<u8> {
	let mut wire = Wire { v: 1, parts: Vec::new() };
	let mut at = 0;
	for part in parts {
		if at < part.range.start {
			wire.parts.push(WirePart::Text(&text[at..part.range.start]));
		}
		if let Some(atom) = part.atom {
			wire.parts.push(WirePart::Atom(atom));
		} else {
			let plain = part.plain.unwrap_or_else(|| &text[part.range.clone()]);
			if !plain.is_empty() {
				wire.parts.push(WirePart::Text(plain));
			}
		}
		at = part.range.end;
	}
	if at < text.len() {
		wire.parts.push(WirePart::Text(&text[at..]));
	}
	serde_json::to_vec(&wire).expect("RichText clipboard payload is JSON")
}

/// An image of [`Copied::decor`] whose blob is at hand.
struct Shown<'a> {
	/// Its MIME type, as its bytes tell.
	mime:   &'static str,
	/// Its format.
	format: Format,
	/// The encoded image.
	bytes:  &'a [u8],
}

/// Blob `id` of `surfaces` as an image HTML can carry.
fn picture<'a>(surfaces: &'a Surfaces, id: &str) -> Option<Shown<'a>> {
	let bytes = surfaces.blob(id)?.bytes();
	let kind = stencil_filetype::clipboard::sniff_picture(bytes)?;
	Some(Shown { mime: kind.mime(), format: Format::from_file_type(kind)?, bytes })
}

/// The text the pasted text labeled `label` among `attachments` stands for,
/// when the program sent it.
fn pasted<'a>(attachments: &'a [Attachment], label: &str) -> Option<&'a str> {
	attachments
		.iter()
		.find(|a| a.kind == AttachmentKind::Text && a.label == label)?
		.expansion
		.as_deref()
}

/// `text` with its decoration labels replaced by their plain projections.
fn expand(text: String, parts: &[Part<'_>]) -> String {
	let mut plain = parts
		.iter()
		.filter_map(|part| Some((&part.range, part.plain?)))
		.peekable();
	if plain.peek().is_none() {
		return text;
	}
	let mut out = String::with_capacity(text.len());
	let mut at = 0;
	for (range, content) in plain {
		out.push_str(&text[at..range.start]);
		out.push_str(content);
		at = range.end;
	}
	out.push_str(&text[at..]);
	out
}

fn collect_nested_media<'a>(value: &'a Value, out: &mut Vec<(u64, &'a str)>) {
	match value {
		Value::Array(items) => {
			for item in items {
				collect_nested_media(item, out);
			}
		},
		Value::Object(map) => match map.get("type").and_then(Value::as_str) {
			Some("paste") => {
				if let Some(content) = map.get("content") {
					collect_nested_media(content, out);
				}
			},
			Some("image" | "video") => {
				if let (Some(n), Some(blob)) =
					(map.get("n").and_then(Value::as_u64), map.get("blob").and_then(Value::as_str))
					&& n > 0
					&& !out.iter().any(|(existing, _)| *existing == n)
				{
					out.push((n, blob));
				}
			},
			_ => {},
		},
		_ => {},
	}
}

/// HTML with preserved whitespace and an attribute for each structured atom.
fn html(text: &str, parts: &[Part<'_>], surfaces: &Surfaces) -> String {
	let mut out = String::from(r#"<div style="white-space: pre-wrap">"#);
	let mut at = 0;
	let mut emitted = Vec::new();
	let mut nested = Vec::new();
	for part in parts {
		escape(&mut out, &text[at..part.range.start], false);
		let label = part.plain.unwrap_or_else(|| &text[part.range.clone()]);
		if let Some(image) = &part.image {
			if let Some(n) = part.atom.and_then(|a| a.get("n")).and_then(Value::as_u64) {
				emitted.push(n);
			}
			let _ = write!(out, r#"<img src="data:{};base64,"#, image.mime);
			STANDARD.encode_string(image.bytes, &mut out);
			out.push('"');
			atom_attr(&mut out, part.atom);
			out.push_str(r#" alt=""#);
			if part.atom.is_none() {
				escape(&mut out, label, true);
			}
			out.push_str(r#"">"#);
		} else {
			if let Some(atom) = part.atom {
				if atom.get("type").and_then(Value::as_str) == Some("paste")
					&& let Some(content) = atom.get("content")
				{
					collect_nested_media(content, &mut nested);
				}
				out.push_str("<span");
				atom_attr(&mut out, part.atom);
				out.push('>');
			}
			escape(&mut out, label, false);
			if part.atom.is_some() {
				out.push_str("</span>");
			}
		}
		at = part.range.end;
	}
	escape(&mut out, &text[at..], false);
	for (n, blob) in nested {
		if emitted.contains(&n) {
			continue;
		}
		if let Some(image) = picture(surfaces, blob) {
			let _ =
				write!(out, r#"<img data-omp-image="{n}" hidden src="data:{};base64,"#, image.mime);
			STANDARD.encode_string(image.bytes, &mut out);
			out.push_str(r#"" alt="">"#);
		}
	}
	out.push_str("</div>");
	out
}

fn atom_attr(out: &mut String, atom: Option<&Value>) {
	if let Some(atom) = atom {
		out.push_str(r#" data-omp-atom=""#);
		escape(out, &atom.to_string(), true);
		out.push('"');
	}
}

/// Appends `text` escaped for HTML text, or for a quoted attribute value
/// (`attr`); outside an attribute a line break becomes `<br>`.
fn escape(out: &mut String, text: &str, attr: bool) {
	for c in text.chars() {
		match c {
			'&' => out.push_str("&amp;"),
			'<' => out.push_str("&lt;"),
			'>' => out.push_str("&gt;"),
			'"' if attr => out.push_str("&quot;"),
			'\n' if !attr => out.push_str("<br>"),
			c => out.push(c),
		}
	}
}

/// `image` decoded for the clipboard's picture flavor; `None` when it does
/// not decode or is over [`MAX_SIDE`] px a side.
fn bitmap(image: &Shown<'_>) -> Option<Image> {
	let limits = Limits { side: MAX_SIDE, pixels: u64::from(MAX_SIDE) * u64::from(MAX_SIDE) };
	let decoded = stencil_image::decode(image.format, image.bytes, limits)
		.inspect_err(|error| tracing::debug!(%error, "a copied image did not decode"))
		.ok()?;
	Some(Image {
		width:    decoded.width,
		height:   decoded.height,
		scale:    1.0,
		pixels:   Arc::from(decoded.pixels),
		template: false,
	})
}
