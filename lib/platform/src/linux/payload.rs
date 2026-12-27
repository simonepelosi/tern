//! What the clipboard and drags carry, whichever display server moves it:
//! the media types the host offers and reads, [`Payload`]s of this
//! process's own data, and the conversions between their bytes and
//! [`ClipboardData`] / [`DragData`] (URI lists, PNG images, text, raw
//! flavors of any media type). A selection read ([`Selection`]) answers
//! this process's own from memory and fetches another client's from it,
//! on whichever thread reads: a paste reads it on a worker.

use std::{borrow::Cow, fmt::Write as _, path::PathBuf, sync::Arc};

use stencil_filetype::{
	clipboard::{LINUX_TEXT as TEXT, preferred},
	mime::{
		IMAGE_PNG as PNG, TEXT_HTML as HTML, TEXT_URI_LIST as URI_LIST,
		X_SPECIAL_GNOME_COPIED_FILES as GNOME_FILES,
	},
};

use crate::{Clipboard, ClipboardData, DragData, Image};

/// Data this process offers, by media type.
#[derive(Debug, Default)]
pub struct Payload {
	/// Media types and their bytes.
	pub flavors: Vec<(Cow<'static, str>, Arc<[u8]>)>,
	/// The clipboard contents it was built from.
	pub clip:    ClipboardData,
	/// The drag contents it was built from.
	pub drag:    DragData,
}

impl Payload {
	/// Offers `text` as every text type.
	fn add_text(&mut self, text: &str) {
		let bytes: Arc<[u8]> = Arc::from(text.as_bytes());
		for mime in TEXT {
			self.flavors.push((Cow::Borrowed(mime), Arc::clone(&bytes)));
		}
	}

	/// The clipboard flavors of `data`: its standard flavors, then its
	/// custom ones under their media types (the first of each type not
	/// already offered). [`Self::clip`] keeps the standard flavors only, as
	/// [`Host::clipboard`](crate::Host::clipboard) answers.
	pub fn clipboard(data: &ClipboardData) -> Self {
		let clip = ClipboardData {
			text:      data.text.clone(),
			html:      data.html.clone(),
			image:     data.image.clone(),
			svg_image: None,
			files:     data.files.clone(),
			custom:    Vec::new(),
		};
		let mut payload = Self { clip, ..Self::default() };
		if let Some(text) = &data.text {
			payload.add_text(text);
		}
		if let Some(html) = &data.html {
			payload
				.flavors
				.push((Cow::Borrowed(HTML), Arc::from(html.as_bytes())));
		}
		if let Some(png) = data.image.as_ref().and_then(crate::clipboard_png::encode) {
			payload.flavors.push((Cow::Borrowed(PNG), Arc::from(png)));
		}
		if !data.files.is_empty() {
			let uris: Vec<String> = data.files.iter().map(|path| file_uri(path)).collect();
			payload.flavors.push((
				Cow::Borrowed(URI_LIST),
				Arc::from(format!("{}\r\n", uris.join("\r\n")).as_bytes()),
			));
			payload.flavors.push((
				Cow::Borrowed(GNOME_FILES),
				Arc::from(format!("copy\n{}", uris.join("\n")).as_bytes()),
			));
		}
		for (mime, bytes) in &data.custom {
			if payload.bytes(mime).is_none() {
				payload
					.flavors
					.push((Cow::Owned(mime.clone()), Arc::from(bytes.as_slice())));
			}
		}
		payload
	}

	/// The flavors of plain `text` alone (the primary selection's).
	pub fn text(text: String) -> Self {
		let mut payload = Self::default();
		payload.add_text(&text);
		payload.clip.text = Some(text);
		payload
	}

	/// The flavors of a drag of `data`: files and URLs as a URI list, the
	/// text (else the URLs) as text.
	pub fn drag(data: &DragData) -> Self {
		let mut payload = Self { drag: data.clone(), ..Self::default() };
		let uris: Vec<String> = data
			.files
			.iter()
			.map(|path| file_uri(path))
			.chain(data.urls.iter().cloned())
			.collect();
		if !uris.is_empty() {
			payload.flavors.push((
				Cow::Borrowed(URI_LIST),
				Arc::from(format!("{}\r\n", uris.join("\r\n")).as_bytes()),
			));
		}
		match &data.text {
			Some(text) => payload.add_text(text),
			None if !data.urls.is_empty() => payload.add_text(&data.urls.join("\n")),
			None => {},
		}
		payload
	}

	/// The bytes offered as `mime`.
	pub fn bytes(&self, mime: &str) -> Option<Arc<[u8]>> {
		self
			.flavors
			.iter()
			.find(|(m, _)| *m == mime)
			.map(|(_, bytes)| Arc::clone(bytes))
	}

	/// The distinct media types offered, in order.
	pub fn offered_types(&self) -> Vec<String> {
		types_of(self.flavors.iter().map(|(mime, _)| &**mime))
	}

	/// The bytes of each of `types` offered, in order (the first of each).
	pub fn offered_flavors(&self, types: &[&str]) -> Vec<(String, Vec<u8>)> {
		flavors_of(self.flavors.iter().map(|(mime, _)| &**mime), types, |mime| {
			self.bytes(mime).map(|bytes| bytes.to_vec())
		})
	}
}

/// The distinct media types among `offered`, in order.
pub fn types_of<'a>(offered: impl IntoIterator<Item = &'a str>) -> Vec<String> {
	let mut types: Vec<String> = Vec::new();
	for mime in offered {
		if !types.iter().any(|t| t == mime) {
			types.push(mime.to_owned());
		}
	}
	types
}

/// The bytes of each of `types` among the media types `offered`, in their
/// order (the first of each; skipped when `fetch` cannot read it): `fetch`
/// reads the bytes of an offered media type.
pub fn flavors_of<'a>(
	offered: impl IntoIterator<Item = &'a str>,
	types: &[&str],
	mut fetch: impl FnMut(&str) -> Option<Vec<u8>>,
) -> Vec<(String, Vec<u8>)> {
	let mut found: Vec<(String, Vec<u8>)> = Vec::new();
	for mime in offered {
		if !types.contains(&mime) || found.iter().any(|(m, _)| m == mime) {
			continue;
		}
		if let Some(bytes) = fetch(mime) {
			found.push((mime.to_owned(), bytes));
		}
	}
	found
}

/// What reading another client's selection asks of it: the media types it
/// offers and the bytes of one. Either may wait on that client (bounded by
/// the display server's read timeout), so a paste asks on a worker
/// ([`Clipboard::detach`]).
pub trait Fetch: Send + Sync {
	/// The media types offered, in the owner's order (the selection
	/// protocol's own targets left out).
	fn offered(&self) -> Vec<String>;
	/// The bytes of offered media type `mime`; `None` when they cannot be
	/// read.
	fn fetch(&self, mime: &str) -> Option<Vec<u8>>;
}

/// Another client's selection, reusing successful transfers. A paste can
/// read the same text or picture through [`Clipboard::data`],
/// [`Clipboard::data_undecoded`] and [`Clipboard::flavors`]. An owner that
/// encodes on request need only do so once. A failed transfer can still
/// succeed when a paste falls back from the raw flavor to the decoded
/// image.
pub struct Memo<F> {
	inner: F,
	/// The answer per media type; held while the owner is asked, so
	/// concurrent readers share one request.
	read:  parking_lot::Mutex<Vec<(String, Vec<u8>)>>,
}

impl<F: Fetch> Memo<F> {
	/// `inner`'s selection, reusing successful transfers.
	pub fn new(inner: F) -> Self {
		Self { inner, read: parking_lot::Mutex::default() }
	}
}

impl<F: Fetch> Fetch for Memo<F> {
	fn offered(&self) -> Vec<String> {
		self.inner.offered()
	}

	fn fetch(&self, mime: &str) -> Option<Vec<u8>> {
		let mut read = self.read.lock();
		if let Some((_, answer)) = read.iter().find(|(kind, _)| kind == mime) {
			return Some(answer.clone());
		}
		let bytes = self.inner.fetch(mime)?;
		read.push((mime.to_owned(), bytes.clone()));
		Some(bytes)
	}
}

/// The clipboard or the primary selection as a read found it: this
/// process's own, answered from memory, or another client's, fetched from
/// it ([`Fetch`]). Sendable and cheap to clone, so a paste reads it on a
/// worker thread ([`Clipboard::detach`]).
#[derive(Clone)]
pub enum Selection {
	/// Nothing is selected.
	Empty,
	/// This process's own flavors.
	Served(Arc<Payload>),
	/// Another client's.
	Remote(Arc<dyn Fetch>),
}

impl Clipboard for Selection {
	fn text(&self) -> Option<String> {
		match self {
			Self::Empty => None,
			Self::Served(payload) => payload.clip.text.clone(),
			Self::Remote(remote) => {
				let offered = remote.offered();
				let mime = preferred(offered.iter().map(String::as_str), &TEXT)?;
				remote.fetch(mime).map(|bytes| text_of(&bytes))
			},
		}
	}

	fn data(&self) -> ClipboardData {
		self.read(true)
	}

	fn data_undecoded(&self) -> ClipboardData {
		self.read(false)
	}

	fn types(&self) -> Vec<String> {
		match self {
			Self::Empty => Vec::new(),
			Self::Served(payload) => payload.offered_types(),
			Self::Remote(remote) => types_of(remote.offered().iter().map(String::as_str)),
		}
	}

	fn flavors(&self, types: &[&str]) -> Vec<(String, Vec<u8>)> {
		match self {
			Self::Empty => Vec::new(),
			Self::Served(payload) => payload.offered_flavors(types),
			Self::Remote(remote) => {
				let offered = remote.offered();
				flavors_of(offered.iter().map(String::as_str), types, |mime| remote.fetch(mime))
			},
		}
	}

	fn detach(&self) -> Option<Box<dyn Clipboard + Send>> {
		Some(Box::new(self.clone()))
	}
}

impl Selection {
	/// The standard flavors, the image decoded only when `decode`.
	fn read(&self, decode: bool) -> ClipboardData {
		match self {
			Self::Empty => ClipboardData::default(),
			Self::Served(payload) if decode => {
				let mut clip = payload.clip.clone();
				if clip.image.is_none() && clip.files.is_empty() {
					clip.image = payload.bytes(PNG).and_then(|png| decode_png(&png));
				}
				clip
			},
			Self::Served(payload) => ClipboardData { image: None, ..payload.clip.clone() },
			Self::Remote(remote) => {
				let offered = remote.offered();
				clipboard_of(offered.iter().map(String::as_str), |mime| remote.fetch(mime), decode)
			},
		}
	}
}

/// Clipboard contents from its flavors: `fetch` reads the bytes of a media
/// type the owner offers, `offered` lists them. The image is fetched and
/// decoded only when `decode`
/// ([`Clipboard::data_undecoded`](crate::Clipboard::data_undecoded)).
pub fn clipboard_of<'a>(
	offered: impl IntoIterator<Item = &'a str> + Clone,
	mut fetch: impl FnMut(&'a str) -> Option<Vec<u8>>,
	decode: bool,
) -> ClipboardData {
	let mut read = |wanted: &[&str]| preferred(offered.clone(), wanted).and_then(&mut fetch);
	let text = read(&TEXT).map(|b| text_of(&b));
	let html = read(&[HTML]).map(|b| text_of(&b));
	let files = read(&[URI_LIST]).map_or_default(|list| parse_uris(&text_of(&list)).0);
	// Copied files carry their icon: it is not a pasted image.
	let image = if decode && files.is_empty() {
		read(&[PNG]).and_then(|png| decode_png(&png))
	} else {
		None
	};
	ClipboardData { text, html, image, svg_image: None, files, custom: Vec::new() }
}

/// What a drag carries from its flavors: files and URLs from its URI list,
/// text from its text (see [`clipboard_of`] for `offered` and `fetch`).
pub fn drag_of<'a>(
	offered: impl IntoIterator<Item = &'a str> + Clone,
	mut fetch: impl FnMut(&'a str) -> Option<Vec<u8>>,
) -> DragData {
	let mut read = |wanted: &[&str]| preferred(offered.clone(), wanted).and_then(&mut fetch);
	let (files, urls) = read(&[URI_LIST]).map_or_default(|list| parse_uris(&text_of(&list)));
	let text = read(&TEXT).map(|bytes| text_of(&bytes));
	DragData { files, blobs: Vec::new(), text, urls }
}

/// Text from offered bytes (lossy UTF-8, NUL-trimmed).
pub fn text_of(bytes: &[u8]) -> String {
	String::from_utf8_lossy(bytes)
		.trim_end_matches('\0')
		.to_owned()
}

/// The `file://` URI of `path`, percent-encoded.
pub(super) fn file_uri(path: &std::path::Path) -> String {
	use std::os::unix::ffi::OsStrExt;
	let mut uri = String::from("file://");
	for &byte in path.as_os_str().as_bytes() {
		if byte.is_ascii_alphanumeric() || b"/-_.~".contains(&byte) {
			uri.push(char::from(byte));
		} else {
			let _ = write!(uri, "%{byte:02X}");
		}
	}
	uri
}

/// Files (local `file://` URIs, decoded) and other URLs of a
/// `text/uri-list`.
fn parse_uris(list: &str) -> (Vec<PathBuf>, Vec<String>) {
	use std::os::unix::ffi::OsStringExt;
	let (mut files, mut urls) = (Vec::new(), Vec::new());
	for line in list
		.lines()
		.map(str::trim)
		.filter(|l| !l.is_empty() && !l.starts_with('#'))
	{
		let local = line
			.strip_prefix("file://localhost")
			.or_else(|| line.strip_prefix("file://"))
			.filter(|path| path.starts_with('/'));
		match local {
			Some(path) => {
				let bytes = stencil_encoding::percent::decode(path.as_bytes());
				files.push(PathBuf::from(std::ffi::OsString::from_vec(bytes.into_owned())));
			},
			None => urls.push(line.to_owned()),
		}
	}
	(files, urls)
}

/// A PNG as an image at scale 1.
fn decode_png(bytes: &[u8]) -> Option<Image> {
	let decoded =
		stencil_image::decode(stencil_image::Format::Png, bytes, stencil_image::Limits::NONE);
	let image = match decoded {
		Ok(image) => image,
		Err(err) => {
			tracing::warn!(error = %err, "cannot decode the clipboard image");
			return None;
		},
	};
	Some(Image {
		width:    image.width,
		height:   image.height,
		scale:    1.0,
		pixels:   Arc::from(image.pixels),
		template: false,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn uri_lists_split_local_files_from_links_and_decode_them() {
		let (files, urls) = parse_uris(
			"# comment\r\nfile:///tmp/a%20b.txt\r\nfile://localhost/etc/hosts\r\nhttps://x.dev/?q=1\r\n",
		);
		assert_eq!(files, [PathBuf::from("/tmp/a b.txt"), PathBuf::from("/etc/hosts")]);
		assert_eq!(urls, ["https://x.dev/?q=1"]);
	}

	#[test]
	fn file_uris_round_trip_through_the_parser() {
		let path = PathBuf::from("/home/me/100% [draft].md");
		let (files, _) = parse_uris(&file_uri(&path));
		assert_eq!(files, [path]);
	}

	/// Another client's selection offering `offered`, each type's bytes its
	/// name, recording what is fetched.
	struct Owner {
		offered: Vec<String>,
		asked:   parking_lot::Mutex<Vec<String>>,
	}

	impl Fetch for Owner {
		fn offered(&self) -> Vec<String> {
			self.offered.clone()
		}

		fn fetch(&self, mime: &str) -> Option<Vec<u8>> {
			self.asked.lock().push(mime.to_owned());
			Some(mime.as_bytes().to_vec())
		}
	}

	fn remote(offered: &[&str]) -> (Arc<Owner>, Selection) {
		let owner = Arc::new(Owner {
			offered: offered.iter().map(|&mime| mime.to_owned()).collect(),
			asked:   parking_lot::Mutex::default(),
		});
		(Arc::clone(&owner), Selection::Remote(owner))
	}

	#[test]
	fn an_undecoded_read_never_fetches_the_image() {
		let (owner, selection) = remote(&["UTF8_STRING", PNG]);
		let detached = selection.detach().unwrap();
		let data = detached.data_undecoded();
		assert_eq!(data.text.as_deref(), Some("UTF8_STRING"));
		assert!(!owner.asked.lock().iter().any(|mime| mime == PNG));
	}

	#[test]
	fn a_memoized_selection_asks_its_owner_once_per_type() {
		let owner = Arc::new(Owner {
			offered: vec![String::from("UTF8_STRING"), String::from(PNG)],
			asked:   parking_lot::Mutex::default(),
		});
		/// The owner, shared so the test reads what it was asked.
		struct Shared(Arc<Owner>);
		impl Fetch for Shared {
			fn offered(&self) -> Vec<String> {
				self.0.offered()
			}

			fn fetch(&self, mime: &str) -> Option<Vec<u8>> {
				self.0.fetch(mime)
			}
		}
		let selection = Selection::Remote(Arc::new(Memo::new(Shared(Arc::clone(&owner)))));
		let detached = selection.detach().unwrap();
		assert_eq!(detached.data_undecoded().text.as_deref(), Some("UTF8_STRING"));
		assert_eq!(detached.text().as_deref(), Some("UTF8_STRING"));
		let _ = detached.data();
		assert_eq!(detached.flavors(&[PNG])[0].1, PNG.as_bytes());
		assert_eq!(detached.flavors(&[PNG])[0].1, PNG.as_bytes());
		assert_eq!(*owner.asked.lock(), ["UTF8_STRING", PNG]);
	}

	#[test]
	fn a_failed_raw_transfer_can_still_paste_the_decoded_image() {
		use stencil_color::Rgba8;

		const PIXEL: Rgba8 = Rgba8([19, 17, 13, 255]);
		struct Busy(parking_lot::Mutex<bool>);
		impl Fetch for Busy {
			fn offered(&self) -> Vec<String> {
				vec![String::from(PNG)]
			}

			fn fetch(&self, _: &str) -> Option<Vec<u8>> {
				if std::mem::take(&mut *self.0.lock()) {
					return None;
				}
				let mut png = Vec::new();
				stencil_image::encode_png(1, 1, &[PIXEL], &mut png).unwrap();
				Some(png)
			}
		}
		let selection = Selection::Remote(Arc::new(Memo::new(Busy(parking_lot::Mutex::new(true)))));
		assert!(selection.flavors(&[PNG]).is_empty());
		assert_eq!(&*selection.data().image.unwrap().pixels, &[PIXEL]);
	}

	#[test]
	fn reading_text_fetches_the_text_alone() {
		let (owner, selection) = remote(&[HTML, "UTF8_STRING", PNG]);
		assert_eq!(selection.detach().unwrap().text().as_deref(), Some("UTF8_STRING"));
		assert_eq!(*owner.asked.lock(), ["UTF8_STRING"]);
	}

	#[test]
	fn reading_prefers_the_first_wanted_type_the_owner_offers() {
		let offered = ["STRING", "text/uri-list", "UTF8_STRING"];
		let mut asked = Vec::new();
		let clip = clipboard_of(
			offered,
			|mime| {
				asked.push(mime);
				Some(mime.as_bytes().to_vec())
			},
			true,
		);
		assert_eq!(clip.text.as_deref(), Some("UTF8_STRING"), "UTF-8 text before Latin-1");
		assert_eq!(asked, ["UTF8_STRING", "text/uri-list"], "only offered types are read");
	}

	#[test]
	fn served_selection_lazily_decodes_custom_png_on_data_only() {
		use stencil_color::Rgba8;

		let image = Image {
			width:    2,
			height:   1,
			scale:    1.0,
			pixels:   [Rgba8([19, 17, 13, 255]), Rgba8([7, 5, 3, 255])].into(),
			template: false,
		};
		let png = crate::clipboard_png::encode(&image).expect("encode test png");

		let data =
			ClipboardData { custom: vec![(PNG.to_owned(), png.clone())], ..ClipboardData::default() };
		let selection = Selection::Served(Arc::new(Payload::clipboard(&data)));
		assert!(selection.data_undecoded().image.is_none());

		let decoded = selection
			.data()
			.image
			.expect("served raw PNG decodes on data()");
		assert_eq!(decoded.width, 2);
		assert_eq!(decoded.height, 1);
		assert!((decoded.scale - 1.0).abs() < f64::EPSILON);
		assert_eq!(&*decoded.pixels, &*image.pixels);

		let with_files = ClipboardData {
			files: vec![PathBuf::from("/tmp/a.png")],
			custom: vec![(PNG.to_owned(), png)],
			..ClipboardData::default()
		};
		let with_files_selection = Selection::Served(Arc::new(Payload::clipboard(&with_files)));
		assert!(with_files_selection.data().image.is_none());
	}
}
