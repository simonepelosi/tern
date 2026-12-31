//! [`MediaView`]: the one media viewer every host shows a file's media in.
//!
//! Given what a file holds ([`Media`]), it shows the matching view and
//! hides the others: rasters and SVG drawings in an [`ImageView`] (zoom,
//! pan, `ⓘ` facts), 3D models in a [`ModelView`], PDFs in an
//! [`ExternalView`] (the platform's reader), audio in an [`AudioView`] (the
//! GPU player: a waveform to scrub, transport, speed, loop, volume), video in
//! a [`VideoView`] (the GPU player: a timeline to scrub, frame stepping,
//! speed, loop, volume), and anything else as a card (an icon, a title, a
//! detail).
//! Views mount on first need and keep
//! their state while hidden, so switching back is instant; showing what
//! shows already costs nothing (the same bytes by [`Arc::ptr_eq`], the same
//! path, the same card text).
//!
//! Who uses it: [`FileView`](crate::FileView)'s Image, Model and External
//! modes (the SVG preview beside its source included), Tern's git compare
//! (two viewers on one [`Link`], the old and new side), and Tern's host for
//! the Tern Surface Protocol's `media` nodes. Hosts tick their viewers with
//! [`tick`] or [`tick_handles`], which moves linked pictures as one
//! ([`super::link`]); views store their own state on their DOM nodes and
//! emit [`EditorAction`](crate::EditorAction).

use std::{
	path::{Path, PathBuf},
	sync::Arc,
};

use stencil_code::{Feel, Kind};
use stencil_icons::{AnyIcon, Icon, IconHandle};
use stencil_kit::decorative_icon;
use stencil_thread::Wake;
use stencil_ui::{Document, NodeId, ui};

use super::{
	ExternalHandle, ImageFacts, ImageHandle, ImageView, Link, ModelFacts, ModelHandle, ModelView,
	link,
};
use crate::{AudioHandle, AudioView, EditorAction, VideoHandle, VideoView, host::with_state};

/// What a [`MediaView`] shows.
#[derive(Clone, Copy, Debug)]
pub enum Media<'a> {
	/// A raster image's or SVG document's encoded bytes (`ImageView`).
	Picture(&'a Arc<[u8]>),
	/// A 3D model file's bytes, gzip ones too (`ModelView`).
	Model(&'a Arc<[u8]>),
	/// A PDF (or another file the platform reads) at this path on this
	/// machine (`ExternalView`).
	External(&'a Path),
	/// An audio file at this path on this machine (`AudioView`, streamed from
	/// disk).
	Audio(&'a Path),
	/// A video file at this path on this machine (`VideoView`, streamed from
	/// disk).
	Video(&'a Path),
	/// A video held in memory, for a client with no path to stream it from (a
	/// browser).
	VideoBytes(&'a Arc<[u8]>),
	/// No built-in preview is available for this kind of file.
	NoPreview(Kind),
	/// Nothing to draw: a card with `icon`, `title` and `detail` (binary, too
	/// large, missing, failed).
	Card {
		/// The card's icon, from any app's set.
		icon:   AnyIcon,
		/// Its title line.
		title:  &'a str,
		/// The line under it.
		detail: &'a str,
	},
}

impl<'a> Media<'a> {
	/// The media of a file classified as `kind` ([`crate::sniff`]):
	/// Image/Vector → Picture, Model → Model, External, Audio and Video shown
	/// from `local` when it is given (else a Card saying it needs a local
	/// copy), anything else → a "No preview" Card naming the kind.
	pub fn of(kind: Kind, bytes: &'a Arc<[u8]>, local: Option<&'a Path>) -> Self {
		match kind {
			Kind::Image | Kind::Vector => Self::Picture(bytes),
			Kind::Model => Self::Model(bytes),
			Kind::External | Kind::Audio | Kind::Video => {
				local.map_or(Self::NoPreview(kind), |path| Self::on_disk(kind, path))
			},
			_ => Self::NoPreview(kind),
		}
	}

	/// A file of `kind` shown from `path` on this machine, never read whole:
	/// audio and video in their players, anything else (a PDF) in the
	/// platform's reader.
	pub const fn on_disk(kind: Kind, path: &'a Path) -> Self {
		match kind {
			Kind::Audio => Self::Audio(path),
			Kind::Video => Self::Video(path),
			_ => Self::External(path),
		}
	}
}

/// The facts of what a [`MediaView`] shows ([`MediaView::facts`]).
#[derive(Clone, Debug, PartialEq)]
pub enum MediaFacts {
	/// A picture's.
	Image(ImageFacts),
	/// A 3D model's.
	Model(ModelFacts),
}

/// Which of a [`MediaView`]'s views shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Shown {
	/// None: the host shows something else.
	#[default]
	None,
	/// The image view.
	Picture,
	/// The model view.
	Model,
	/// The external view (or the card standing in for it).
	External,
	/// The audio player.
	Audio,
	/// The video player.
	Video,
	/// The card.
	Card,
}

/// The card: `.ed-mcard` holding an `.ed-meta` (the file view's metadata
/// card look).
struct Card {
	/// `.ed-mcard`.
	root:   NodeId,
	/// `.ed-meta`: hosts may add an action row.
	body:   NodeId,
	/// `.ed-meta-ic`.
	icon:   NodeId,
	/// `.ed-meta-t`.
	title:  NodeId,
	/// `.ed-meta-note`.
	detail: NodeId,
	/// What it shows.
	shown:  Option<(AnyIcon, String, String)>,
}

impl Card {
	/// Mounts an empty card into `parent`.
	fn mount(doc: &mut Document, parent: NodeId) -> Self {
		let (mut body, mut icon, mut title, mut detail) =
			(NodeId::default(), NodeId::default(), NodeId::default(), NodeId::default());
		let root = ui!(retain doc, parent =>
			<div class="ed-mcard">
				<div ref={&mut body} class="ed-meta" role="status">
					<span ref={&mut icon} class="ed-meta-ic"/>
					<div ref={&mut title} class="ed-meta-t"/>
					<div ref={&mut detail} class="ed-meta-note"/>
				</div>
			</div>
		);
		Self { root, body, icon, title, detail, shown: None }
	}

	/// Shows `icon`, `title` and `detail` unless they show already.
	fn set(&mut self, doc: &mut Document, icon: AnyIcon, title: &str, detail: &str) {
		if self
			.shown
			.as_ref()
			.is_some_and(|(i, t, d)| *i == icon && t == title && d == detail)
		{
			return;
		}
		doc.reconcile_children(
			self.icon,
			[(self.icon, (), icon)],
			|doc, parent, (), icon| decorative_icon(doc, *icon, parent),
			|doc, node, (), icon| IconHandle { root: node }.show(doc, *icon),
		);
		doc.set_text(self.title, title);
		doc.set_text(self.detail, detail);
		doc.set_attr(
			self.body,
			"aria-label",
			stencil_i18n::tr!("media_preview.card_aria", title = title, detail = detail),
		);
		self.shown = Some((icon, title.to_owned(), detail.to_owned()));
	}
}

/// Handle to a [`MediaView`] stored on its container node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MediaHandle {
	pub(crate) root: NodeId,
}

impl MediaHandle {
	/// Mounts an empty [`MediaView`] on `parent` with toolbar controls in
	/// `tools`.
	pub fn mount(doc: &mut Document, parent: NodeId, tools: NodeId) -> Self {
		Self::mount_view(doc, MediaView::new(parent, tools))
	}

	/// Stores `view` as state on its container node (`parent`) and returns its
	/// handle.
	pub fn mount_view(doc: &mut Document, view: MediaView) -> Self {
		let root = view.parent;
		doc.set_state(root, view);
		Self { root }
	}

	/// Wraps an already-mounted media container node.
	#[must_use]
	pub const fn from_root(root: NodeId) -> Self {
		Self { root }
	}

	/// The container node (`parent`) passed to [`MediaView::new`].
	#[must_use]
	pub const fn root(self) -> NodeId {
		self.root
	}

	/// Borrows the mounted [`MediaView`].
	#[must_use]
	pub fn get(self, doc: &Document) -> Option<&MediaView> {
		doc.state(self.root)
	}

	/// Borrows the mounted [`MediaView`] mutably alongside `doc`.
	pub fn with<R>(
		self,
		doc: &mut Document,
		f: impl FnOnce(&mut Document, &mut MediaView) -> R,
	) -> Option<R> {
		with_state::<MediaView, R>(doc, self.root, f)
	}

	/// Unmounts the viewer's child views and cards (preserving `root`).
	pub fn unmount(self, doc: &mut Document) {
		if let Some(view) = doc.take_state::<MediaView>(self.root) {
			view.unmount(doc);
		}
	}
}

/// The common media viewer (see the module docs).
pub struct MediaView {
	/// Where the views mount.
	parent:        NodeId,
	/// Where their controls mount (zoom menu, `ⓘ`).
	tools:         NodeId,
	/// The image view, mounted on first need.
	image:         Option<ImageHandle>,
	/// The model view, mounted on first need.
	model:         Option<ModelHandle>,
	/// The external view, mounted on first need.
	external:      Option<ExternalHandle>,
	/// The audio player, mounted on first need.
	audio:         Option<AudioHandle>,
	/// The video player, mounted on first need.
	video:         Option<VideoHandle>,
	/// The players play into a silent deterministic sink (a host's ephemeral
	/// session: headless shots).
	headless:      bool,
	/// The card, mounted on first need.
	card:          Option<Card>,
	/// Which view shows.
	shown:         Shown,
	/// The bytes the image view shows.
	picture:       Option<Arc<[u8]>>,
	/// The bytes the model view shows.
	model_bytes:   Option<Arc<[u8]>>,
	/// The path the external view shows.
	path:          Option<PathBuf>,
	/// The external file's name (its card's title when it cannot show).
	name:          String,
	/// The link the picture joins (now and when it mounts).
	link:          Option<Link>,
	/// An external file that cannot show here swaps in the card (off: the
	/// host shows its own, as the file view's metadata card).
	external_card: bool,
	/// The model facts last seen (their change is reported).
	model_facts:   Option<ModelFacts>,
	/// What shows changed since the host last asked.
	facts_changed: bool,
	/// A finger drives the views ([`MediaView::set_touch`]).
	touch:         bool,
	/// The image view keeps its pointer readout ([`MediaView::with_readout`]).
	readout:       bool,
}

impl MediaView {
	/// An empty viewer: views mount into `parent` on first need, their
	/// controls (zoom menu, `ⓘ`) into `tools`.
	pub const fn new(parent: NodeId, tools: NodeId) -> Self {
		Self {
			parent,
			tools,
			image: None,
			model: None,
			external: None,
			audio: None,
			video: None,
			headless: false,
			card: None,
			shown: Shown::None,
			picture: None,
			model_bytes: None,
			path: None,
			name: String::new(),
			link: None,
			external_card: true,
			model_facts: None,
			facts_changed: false,
			touch: false,
			readout: false,
		}
	}

	/// The image view keeps the color under the pointer current, for a host
	/// that shows it ([`ImageView::set_readout`]).
	#[must_use]
	pub const fn with_readout(mut self) -> Self {
		self.readout = true;
		self
	}

	/// The players play into a silent deterministic sink when `headless`
	/// ([`AudioView::set_headless`], [`VideoView::set_headless`]): a host's
	/// ephemeral session.
	#[must_use]
	pub const fn with_headless(mut self, headless: bool) -> Self {
		self.headless = headless;
		self
	}

	/// Whether a finger drives the views (a phone): the image's and the
	/// model's phone parts in the tools slot ([`ImageView::set_touch`],
	/// [`ModelView::set_touch`]), now and as they mount.
	pub fn set_touch(&mut self, doc: &mut Document, on: bool) {
		if self.touch == on {
			return;
		}
		self.touch = on;
		if let Some(image) = self.image {
			image.with(doc, |doc, img| img.set_touch(doc, on));
		}
		if let Some(model) = self.model {
			model.with(doc, |doc, mdl| mdl.set_touch(doc, on));
		}
	}

	/// The file view shows its own metadata card for an external file the
	/// platform cannot show here, so the viewer shows none.
	#[must_use]
	pub const fn without_external_card(mut self) -> Self {
		self.external_card = false;
		self
	}

	/// Shows `media` named `name` (the file's path or name: decoders, menus,
	/// labels; models resolve their sibling files against it); cheap when it
	/// is what shows already ([`Arc::ptr_eq`] on bytes, the same path, the
	/// same card text). Hides the other views (they keep their state).
	pub fn show(&mut self, doc: &mut Document, media: Media<'_>, name: &str, waker: &Wake) {
		match media {
			Media::Picture(bytes) => {
				self.reveal(doc, Shown::Picture);
				if self.picture.as_ref().is_some_and(|s| Arc::ptr_eq(s, bytes)) {
					return;
				}
				self.picture = Some(Arc::clone(bytes));
				let bytes = Arc::clone(bytes);
				self
					.ensure_image(doc)
					.with(doc, |doc, img| img.load(doc, bytes, name, waker));
			},
			Media::Model(bytes) => {
				self.reveal(doc, Shown::Model);
				if self
					.model_bytes
					.as_ref()
					.is_some_and(|s| Arc::ptr_eq(s, bytes))
				{
					return;
				}
				self.model_bytes = Some(Arc::clone(bytes));
				let bytes = Arc::clone(bytes);
				self
					.ensure_model(doc)
					.with(doc, |doc, mdl| mdl.load(doc, bytes, name, waker));
			},
			Media::External(path) => {
				self.reveal(doc, Shown::External);
				if self.external.is_some() && self.path.as_deref() == Some(path) {
					return;
				}
				self.path = Some(path.to_owned());
				name.clone_into(&mut self.name);
				let fallback = stencil_i18n::tr!("media_preview.not_local");
				self
					.ensure_external(doc)
					.with(doc, |doc, ext| ext.show(doc, Some(path), name, &fallback));
				self.sync_external(doc);
			},
			Media::Audio(path) => {
				self.reveal(doc, Shown::Audio);
				name.clone_into(&mut self.name);
				self
					.ensure_audio(doc, waker)
					.with(doc, |doc, audio| audio.show_path(doc, path, name));
			},
			Media::Video(path) => {
				self.reveal(doc, Shown::Video);
				name.clone_into(&mut self.name);
				self
					.ensure_video(doc, waker)
					.with(doc, |doc, video| video.show_path(doc, path));
			},
			Media::VideoBytes(bytes) => {
				self.reveal(doc, Shown::Video);
				name.clone_into(&mut self.name);
				self
					.ensure_video(doc, waker)
					.with(doc, |doc, video| video.show_bytes(doc, bytes, name));
			},
			Media::NoPreview(kind) => {
				let (icon, detail) = match kind {
					Kind::External => (Icon::File.any(), stencil_i18n::tr!("media_preview.not_local")),
					Kind::Code | Kind::Markdown | Kind::Markup => {
						(kind.icon().any(), stencil_i18n::tr!("media_preview.text"))
					},
					Kind::Hex => (kind.icon().any(), stencil_i18n::tr!("media_preview.binary")),
					Kind::Document => (kind.icon().any(), stencil_i18n::tr!("media_preview.word")),
					Kind::Archive => (kind.icon().any(), kind.label()),
					Kind::Diagram => (kind.icon().any(), kind.label()),
					Kind::Slides => (kind.icon().any(), kind.label()),
					Kind::Font => (kind.icon().any(), kind.label()),
					Kind::Audio | Kind::Video => (kind.icon().any(), kind.label()),
					_ => (kind.icon().any(), stencil_i18n::tr!("media_preview.unsupported")),
				};
				self.show_card(doc, icon, &stencil_i18n::tr!("media_preview.title"), &detail);
			},
			Media::Card { icon, title, detail } => self.show_card(doc, icon, title, detail),
		}
	}

	/// Mounts or updates the metadata card and clears the previous source.
	fn show_card(&mut self, doc: &mut Document, icon: AnyIcon, title: &str, detail: &str) {
		let parent = self.parent;
		self
			.card
			.get_or_insert_with(|| Card::mount(doc, parent))
			.set(doc, icon, title, detail);
		self.reveal(doc, Shown::Card);
		// A card stands in for whatever showed: showing that again
		// loads it again.
		self.picture = None;
		self.model_bytes = None;
		self.path = None;
	}

	/// Hides everything (the host shows something else in `parent`, e.g.
	/// the file view's text modes).
	pub fn hide(&mut self, doc: &mut Document) {
		self.reveal(doc, Shown::None);
	}

	/// Shows view `shown`, hiding the others (they keep their state); views
	/// not mounted yet take their visibility as they mount.
	pub(crate) fn reveal(&mut self, doc: &mut Document, shown: Shown) {
		if self.shown != shown {
			// A hidden player falls silent.
			if self.shown == Shown::Audio
				&& let Some(audio) = self.audio
			{
				audio.with(doc, |_, v| v.pause());
			}
			if self.shown == Shown::Video
				&& let Some(video) = self.video
			{
				video.with(doc, |_, v| v.pause());
			}
			self.shown = shown;
			self.facts_changed = true;
		}
		self.apply(doc);
	}

	/// Toggles every mounted view's `ed-off` by what shows.
	fn apply(&self, doc: &mut Document) {
		if let Some((root, tools)) = self
			.image
			.and_then(|h| h.get(doc))
			.map(|v| (v.root(), v.tools()))
		{
			off(doc, [root, tools], self.shown != Shown::Picture);
		}
		if let Some((root, tools)) = self
			.model
			.and_then(|h| h.get(doc))
			.map(|v| (v.root(), v.tools()))
		{
			off(doc, [root, tools], self.shown != Shown::Model);
		}
		let unavailable = self
			.external
			.and_then(|h| h.get(doc))
			.is_some_and(|e| e.unavailable().is_some());
		if let Some(external) = self.external {
			doc.toggle_class(external.root(), "ed-off", self.shown != Shown::External || unavailable);
		}
		if let Some(audio) = self.audio {
			doc.toggle_class(audio.root(), "ed-off", self.shown != Shown::Audio);
		}
		if let Some(video) = self.video {
			doc.toggle_class(video.root(), "ed-off", self.shown != Shown::Video);
		}
		if let Some(card) = &self.card {
			doc.toggle_class(card.root, "ed-off", !self.card_shown(unavailable));
		}
	}

	/// Whether the card shows (`unavailable`: the external file cannot).
	fn card_shown(&self, unavailable: bool) -> bool {
		self.shown == Shown::Card
			|| (self.shown == Shown::External && unavailable && self.external_card)
	}

	/// Joins `link` (pan/zoom compare; `None`: on its own again); applies to
	/// the picture now and when it mounts later.
	pub fn link(&mut self, doc: &mut Document, link: Option<&Link>) {
		self.link = link.cloned();
		if let Some(image) = self.image {
			image.with(doc, |_, img| img.link(link));
		}
	}

	/// Handle to the mounted image view, if mounted.
	#[must_use]
	pub const fn image(&self) -> Option<ImageHandle> {
		self.image
	}

	/// The bytes of the picture showing (Tern's surface media open them in
	/// its lightbox); `None` while a model, external file, card or nothing
	/// shows.
	pub fn picture(&self) -> Option<&Arc<[u8]>> {
		self
			.picture
			.as_ref()
			.filter(|_| self.shown == Shown::Picture)
	}

	/// Mounts the image view (on the viewer's link) unless it is there.
	pub fn ensure_image(&mut self, doc: &mut Document) -> ImageHandle {
		if let Some(handle) = self.image {
			return handle;
		}
		let handle = ImageView::mount(doc, self.parent, self.tools);
		let link = self.link.clone();
		let readout = self.readout;
		let touch = self.touch;
		let hidden = self.shown != Shown::Picture;
		let tools = handle
			.with(doc, |doc, img| {
				img.link(link.as_ref());
				img.set_readout(readout);
				if touch {
					img.set_touch(doc, true);
				}
				img.tools()
			})
			.expect("mounted image view");
		off(doc, [handle.root(), tools], hidden);
		self.image = Some(handle);
		handle
	}

	/// Handle to the mounted model view, if mounted.
	#[must_use]
	pub const fn model(&self) -> Option<ModelHandle> {
		self.model
	}

	/// Mounts the model view unless it is there.
	pub(crate) fn ensure_model(&mut self, doc: &mut Document) -> ModelHandle {
		if let Some(handle) = self.model {
			return handle;
		}
		let handle = ModelView::mount(doc, self.parent, self.tools);
		let touch = self.touch;
		let hidden = self.shown != Shown::Model;
		let tools = handle
			.with(doc, |doc, mdl| {
				if touch {
					mdl.set_touch(doc, true);
				}
				mdl.tools()
			})
			.expect("mounted model view");
		off(doc, [handle.root(), tools], hidden);
		self.model = Some(handle);
		handle
	}

	/// Handle to the mounted external view, if mounted.
	#[must_use]
	pub const fn external(&self) -> Option<ExternalHandle> {
		self.external
	}

	/// Mounts the external view unless it is there.
	pub(crate) fn ensure_external(&mut self, doc: &mut Document) -> ExternalHandle {
		if let Some(handle) = self.external {
			return handle;
		}
		let handle = ExternalHandle::mount(doc, self.parent);
		doc.toggle_class(handle.root(), "ed-off", self.shown != Shown::External);
		self.external = Some(handle);
		handle
	}

	/// Handle to the mounted audio player, if mounted.
	#[must_use]
	pub const fn audio(&self) -> Option<AudioHandle> {
		self.audio
	}

	/// Mounts the audio player unless it is there.
	fn ensure_audio(&mut self, doc: &mut Document, waker: &Wake) -> AudioHandle {
		if let Some(handle) = self.audio {
			return handle;
		}
		let handle = AudioView::mount(doc, self.parent, waker);
		let headless = self.headless;
		handle.with(doc, |_, audio| audio.set_headless(headless));
		doc.toggle_class(handle.root(), "ed-off", self.shown != Shown::Audio);
		self.audio = Some(handle);
		handle
	}

	/// Handle to the mounted video player, if mounted.
	#[must_use]
	pub const fn video(&self) -> Option<VideoHandle> {
		self.video
	}

	/// Mounts the video player unless it is there.
	fn ensure_video(&mut self, doc: &mut Document, waker: &Wake) -> VideoHandle {
		if let Some(handle) = self.video {
			return handle;
		}
		let handle = VideoView::mount(doc, self.parent, waker);
		let headless = self.headless;
		handle.with(doc, |_, video| video.set_headless(headless));
		doc.toggle_class(handle.root(), "ed-off", self.shown != Shown::Video);
		self.video = Some(handle);
		handle
	}

	/// Swaps the card in or out when the external view's availability
	/// changed (the engine failed, or a page loaded); not for hosts showing
	/// their own card.
	fn sync_external(&mut self, doc: &mut Document) {
		if !self.external_card {
			return;
		}
		let Some(external) = self.external else {
			return;
		};
		let reason = external
			.with(doc, |_, ext| {
				ext.take_changed()
					.then(|| ext.unavailable().map(str::to_owned))
			})
			.flatten();
		let Some(reason) = reason else {
			return;
		};
		if let Some(reason) = reason {
			let parent = self.parent;
			self
				.card
				.get_or_insert_with(|| Card::mount(doc, parent))
				.set(doc, Icon::File.any(), &self.name, &reason);
		}
		self.apply(doc);
	}

	/// The shown card's `.ed-meta` node (hosts may add an action row, e.g.
	/// "Pull LFS objects"); `None` while no card shows.
	pub fn card(&self, doc: &Document) -> Option<NodeId> {
		let unavailable = self
			.external
			.and_then(|h| h.get(doc))
			.is_some_and(|e| e.unavailable().is_some());
		self
			.card
			.as_ref()
			.filter(|_| self.card_shown(unavailable))
			.map(|c| c.body)
	}

	/// A model's sibling file arrived (the host's answer to
	/// [`EditorAction::Asset`]; `Err`: why it could not be read), as
	/// [`ModelView::asset`]. Ignored without a model view.
	pub fn asset(&mut self, doc: &mut Document, path: &str, bytes: Result<Arc<[u8]>, String>) {
		if let Some(model) = self.model {
			model.with(doc, |doc, mdl| mdl.asset(doc, path, bytes));
		}
	}

	/// The facts of what shows ([`ImageView::facts`], [`ModelView::facts`]);
	/// `None` for externals, audio, video, cards and nothing.
	pub fn facts(&self, doc: &Document) -> Option<MediaFacts> {
		match self.shown {
			Shown::Picture => self
				.image
				.and_then(|h| h.get(doc))
				.map(|v| MediaFacts::Image(v.facts())),
			Shown::Model => self
				.model
				.and_then(|h| h.get(doc))
				.map(|v| MediaFacts::Model(v.facts())),
			Shown::None | Shown::External | Shown::Audio | Shown::Video | Shown::Card => None,
		}
	}

	/// Whether [`Self::facts`] changed since the last call (another view
	/// shows, a zoom, a frame, a pointer readout, a model parsed).
	pub fn take_facts_changed(&mut self, doc: &mut Document) -> bool {
		let mut changed = std::mem::replace(&mut self.facts_changed, false);
		if self.shown == Shown::Picture
			&& let Some(image) = self.image
		{
			changed |= image
				.with(doc, |_, img| img.take_facts_changed())
				.unwrap_or(false);
		}
		changed
	}

	/// Whether what shows finished its background work: the picture decoded
	/// and on screen or failed ([`ImageView::settled`]), the model parsed
	/// with its files ([`ModelView::settled`]), the external page loaded or
	/// unavailable; trivially for cards and nothing.
	pub fn settled(&self, doc: &Document) -> bool {
		match self.shown {
			Shown::Picture => self
				.image
				.and_then(|h| h.get(doc))
				.is_none_or(ImageView::settled),
			Shown::Model => self
				.model
				.and_then(|h| h.get(doc))
				.is_some_and(ModelView::settled),
			Shown::External => self
				.external
				.and_then(|h| h.get(doc))
				.is_none_or(|e| e.loaded() || e.unavailable().is_some()),
			Shown::Audio => self
				.audio
				.and_then(|h| h.get(doc))
				.is_none_or(AudioView::settled),
			Shown::Video => self
				.video
				.and_then(|h| h.get(doc))
				.is_none_or(VideoView::settled),
			Shown::None | Shown::Card => true,
		}
	}

	/// Unmounts every view and the card, releasing textures.
	pub fn unmount(self, doc: &mut Document) {
		if let Some(image) = self.image {
			image.unmount(doc);
		}
		if let Some(model) = self.model {
			model.unmount(doc);
		}
		if let Some(external) = self.external {
			external.unmount(doc);
		}
		if let Some(audio) = self.audio {
			audio.unmount(doc);
		}
		if let Some(video) = self.video {
			video.unmount(doc);
		}
		if let Some(card) = self.card
			&& doc.contains(card.root)
		{
			doc.remove(card.root);
		}
	}

	/// Advances what shows other than the picture ([`tick`] ticks pictures
	/// together): the model view, its facts, the external card swap.
	fn tick_own(&mut self, doc: &mut Document, now: f64) -> bool {
		let mut more = false;
		if self.shown == Shown::Model
			&& let Some(model) = self.model
		{
			more |= model.tick(doc, now);
			if let Some(facts) = model.get(doc).map(ModelView::facts)
				&& self.model_facts.as_ref() != Some(&facts)
			{
				self.model_facts = Some(facts);
				self.facts_changed = true;
			}
		}
		if self.shown == Shown::Audio
			&& let Some(audio) = self.audio
		{
			more |= audio.tick(doc, now);
		}
		if self.shown == Shown::Video
			&& let Some(video) = self.video
		{
			more |= video.tick(doc, now);
		}
		self.sync_external(doc);
		more
	}

	/// The image view while it shows (the one [`tick`] ticks).
	const fn ticking(view: &Self) -> Option<ImageHandle> {
		if matches!(view.shown, Shown::Picture) {
			view.image
		} else {
			None
		}
	}
}

/// Toggles `ed-off` on `nodes`.
fn off(doc: &mut Document, nodes: [NodeId; 2], hidden: bool) {
	for node in nodes {
		doc.toggle_class(node, "ed-off", hidden);
	}
}

/// Emits [`EditorAction::Feel`] on the first image that crossed a touch detent.
fn emit_detent(doc: &mut Document, images: impl IntoIterator<Item = ImageHandle>) {
	let mut detent = None;
	for image in images {
		if image.with(doc, |_, img| img.take_detent()).unwrap_or(false) && detent.is_none() {
			detent = Some(image.root());
		}
	}
	if let Some(root) = detent {
		doc.after_for(root, 0.0, move |doc| {
			doc.emit(root, EditorAction::Feel(Feel::Light));
		});
	}
}

/// Ticks `views` to `now` (ms): models, external cards, and the shown
/// pictures, linked ones moving together as [`link::tick_handles`] moves them.
/// Returns whether frames are needed.
pub fn tick(doc: &mut Document, views: &mut [&mut MediaView], now: f64) -> bool {
	let mut more = false;
	for view in views.iter_mut() {
		more |= view.tick_own(doc, now);
	}
	more |= link::tick_by_handle(doc, views, now, |view| MediaView::ticking(view));
	emit_detent(doc, views.iter().filter_map(|view| view.image));
	more
}

/// Ticks mounted [`MediaHandle`]s to `now` (ms): models, external cards, and
/// the shown pictures, linked ones moving together as [`link::tick_handles`]
/// moves them. Returns whether frames are needed.
pub fn tick_handles(doc: &mut Document, handles: &[MediaHandle], now: f64) -> bool {
	let mut more = false;
	let mut ticking = Vec::new();
	let mut images = Vec::new();
	for &handle in handles {
		more |= handle
			.with(doc, |doc, view| {
				if let Some(image) = MediaView::ticking(view) {
					ticking.push(image);
				}
				if let Some(image) = view.image {
					images.push(image);
				}
				view.tick_own(doc, now)
			})
			.unwrap_or(false);
	}
	more |= link::tick_handles(doc, &ticking, now);
	emit_detent(doc, images);
	more
}

#[cfg(test)]
mod tests {
	use std::{path::Path, sync::Arc};

	use stencil_code::Kind;

	use super::Media;

	// Audio and video files used to fall through to the "No preview" card, so
	// a surface's `media` node never played them.
	#[test]
	fn audio_and_video_play_from_a_local_path_and_need_one() {
		let bytes: Arc<[u8]> = Arc::from(&b"\0\0\0\x18ftypmp42"[..]);
		let path = Path::new("/tmp/clip");
		assert!(matches!(Media::of(Kind::Audio, &bytes, Some(path)), Media::Audio(p) if p == path));
		assert!(matches!(Media::of(Kind::Video, &bytes, Some(path)), Media::Video(p) if p == path));
		assert!(matches!(Media::of(Kind::Audio, &bytes, None), Media::NoPreview(Kind::Audio)));
		assert!(matches!(Media::of(Kind::Video, &bytes, None), Media::NoPreview(Kind::Video)));
		assert!(
			matches!(Media::of(Kind::External, &bytes, Some(path)), Media::External(p) if p == path)
		);
		assert!(matches!(Media::on_disk(Kind::Audio, path), Media::Audio(_)));
		assert!(matches!(Media::on_disk(Kind::Video, path), Media::Video(_)));
		assert!(matches!(Media::on_disk(Kind::External, path), Media::External(_)));
	}
}
