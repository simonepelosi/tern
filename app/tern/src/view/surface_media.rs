//! Tern's host for the TSP `media` kind (`docs/src/elements/data.md`).
//!
//! A pane surface's `media` node names a file by path (and `rev`, a git
//! object), and Tern loads it (on the pane's host for a remote program) and
//! shows it in a [`MediaView`] mounted into the node's slot.
//!
//! The surface view tells the window when a slot needs a viewer and when it
//! goes ([`tern_surface::Output::Media`] and
//! [`tern_surface::Output::Unmedia`], routed through
//! [`super::surface::Ask`]): [`mount`] resolves, loads and shows the file
//! (again when the node's `path`, `rev` or `link` change; a new slot element
//! gets a new viewer), [`unmount`] drops the viewer, and a closed pane's
//! viewers go with it ([`keep_panes`]). Each slot holds a bar naming the
//! file (and its `rev`) with the viewer's controls (zoom menu, `ⓘ`) and,
//! while a picture shows, Expand (opening it in the [`lightbox`], as a
//! double-click or smart magnify on the picture does: [`expand`]), and the
//! viewer under it.
//!
//! Which file: `path` resolves as an `open` action's does from that pane:
//! relative to its directory, on its host (or on the attached host its
//! shell's directory is on, after `ssh`). Loading never blocks the window:
//! - without `rev`, the file's hub says what it is ([`file::stat`]); a PDF,
//!   video or audio file on this machine shows from disk, one on another host
//!   is streamed to a [`LocalCopy`] first; anything else up to
//!   [`stencil_code::limits::FULL`] is read whole and classified by its content
//!   ([`stencil_editor::sniff`]);
//! - with `rev`, the repository holding the file's directory reads git object
//!   `<rev>:<path in the repository>` where it runs
//!   ([`RepoSession::read_blob`](stencil_git::repo::RepoSession::read_blob),
//!   LFS objects resolved from that machine's store); a PDF, video or audio
//!   revision is written to a [`LocalCopy`].
//!
//! What cannot show is a card: "Not found" (naming the path, or the
//! revision), "Too large", "LFS object not fetched", "Not in a git
//! repository", "Can't read" (why). A 3D model asks for its sibling files
//! (materials, textures) through `EditorHost::asset`, answered by [`asset`]
//! from the model's directory on the same host, or from the same revision.
//!
//! A file a frame names is read as it arrives ([`poll`] takes
//! [`Outbox::take_named_media`](crate::session::Outbox::take_named_media)),
//! in panes out of sight too, and its bytes kept ([`Kept`]); a slot that goes
//! while its surface stays (virtualized away, its node removed) keeps the
//! bytes it showed. When the node's slot mounts asking for the same file,
//! they show without reading the file, so a picture deleted or rewritten
//! since it was named shows as it was. Files shown from disk (PDF, video,
//! audio) and git revisions are not read ahead, and a screen surface's
//! slots (an app's live view) keep nothing and read their file again. What
//! slots kept goes with their surface ([`forget`]) or pane ([`keep_panes`]),
//! the oldest first past [`KEPT_BYTES`].
//!
//! Slots with the same `link` in one surface share one [`Link`]: their
//! pictures pan and zoom together (a before/after compare). Every viewer
//! ticks each frame ([`tick`], from the stage's tick) with
//! [`media::tick`], which moves linked pictures as one; blob answers are
//! taken after the repositories' poll ([`poll`]).
//!
//! Each viewer has an id of its own ([`owns`]: top four bits `0111`, then a
//! counter), which Tern's `EditorHost` maps back here (`media`, `image`,
//! `asset`, `menu`); git compare sides keep `[1 << 62, 7 << 60)`, SQLite
//! and notebook editors the top bits `10` and `11`.

use std::{
	collections::VecDeque,
	path::{Path, PathBuf},
	sync::Arc,
};

use smallvec::SmallVec;
use stencil_code::{Kind, limits::FULL};
use stencil_editor::{
	EditorAction, EditorPolicy, MediaHandle, MediaView, SNIFF_LEN, VideoFocus, VideoView,
	file::human_size,
	media::{self, Link, Media, Zoom},
};
use stencil_git::{
	asset::Blob,
	repos::{Opening, Place},
};
#[cfg(native)]
use stencil_harness::{CommandError, Settle};
use stencil_i18n::tr;
use stencil_kit::MenuItem;
use stencil_term::{NamedMedia, SurfaceId, SurfaceMode};
use stencil_ui::{Document, NodeId, ui};
use stencil_window::grammar::Grammar;
use tern_icons::Icon;

use super::{
	Tern,
	file::{self, LocalCopy, ReadFrom},
	lightbox::{self, Shot},
	menus,
	services::Capability,
};
use crate::{
	files::wire,
	session::{
		Pane,
		file::FileRef,
		hosts::{self, HostId},
	},
};

/// The top four bits of every surface media viewer's id ([`owns`]).
const IDS: u64 = 0b0111 << 60;

/// The most bytes kept for slots not mounted ([`Kept`]): past it the
/// oldest go, and their slots read their file when they mount.
const KEPT_BYTES: usize = 256 << 20;

/// Settle time after `media wait` holds (ms): the shown frame.
#[cfg(native)]
const SETTLED_MS: f64 = 200.0;

/// Whether `id` is a surface media viewer's (top four bits `0111`, see the
/// module docs): Tern's `EditorHost` routes it here.
pub const fn owns(id: u64) -> bool {
	id >> 60 == IDS >> 60
}

/// The surfaces' media viewers (see the module docs).
#[derive(Default)]
pub struct SurfaceMedia {
	/// Every mounted viewer.
	hosted:     Vec<Hosted>,
	/// What slots not mounted show when they mount, oldest first.
	kept:       VecDeque<Kept>,
	/// The bytes [`Self::kept`] holds, summed.
	kept_bytes: usize,
	/// Files nodes named that are read for [`Self::kept`] ([`snap`]).
	snaps:      Vec<Snap>,
	/// The next viewer's or [`Snap`]'s counter (its id's low bits).
	next:       u64,
}

impl SurfaceMedia {
	/// A new viewer's or [`Snap`]'s id ([`owns`]).
	const fn next_id(&mut self) -> u64 {
		let id = IDS | (self.next & !(0b1111 << 60));
		self.next += 1;
		id
	}

	/// Keeps what `gone`'s slot showed for its node's next slot; nothing
	/// when it showed nothing read whole (a card, a file shown from disk).
	fn keep(&mut self, gone: &Hosted) {
		let (Some(file), Some(bytes)) = (&gone.file, &gone.shot) else {
			return;
		};
		self.hold(Kept {
			pane:  gone.pane,
			key:   gone.key,
			node:  gone.node.clone(),
			asked: gone.asked.clone(),
			file:  file.clone(),
			bytes: Arc::clone(bytes),
		});
	}

	/// Keeps `kept` for its node's next slot in place of what the node kept
	/// before, dropping the oldest kept past [`KEPT_BYTES`].
	fn hold(&mut self, kept: Kept) {
		self.forget_kept(|k| k.pane == kept.pane && k.key == kept.key && k.node == kept.node);
		self.kept_bytes += kept.bytes.len();
		self.kept.push_back(kept);
		while self.kept_bytes > KEPT_BYTES
			&& let Some(old) = self.kept.pop_front()
		{
			self.kept_bytes -= old.bytes.len();
		}
	}

	/// Drops every kept entry `gone` is true of.
	fn forget_kept(&mut self, mut gone: impl FnMut(&Kept) -> bool) {
		let mut freed = 0;
		self.kept.retain(|k| {
			let drop = gone(k);
			if drop {
				freed += k.bytes.len();
			}
			!drop
		});
		self.kept_bytes -= freed;
	}

	/// Takes what node `node` of surface `key` of pane `pane` kept, when it
	/// showed the file `asked` names (a slot asking for another drops it).
	fn take(&mut self, pane: u64, key: SurfaceId, node: &str, asked: &Asked) -> Option<Kept> {
		let at = self
			.kept
			.iter()
			.position(|k| k.pane == pane && k.key == key && k.node == node)?;
		let kept = self.kept.remove(at)?;
		self.kept_bytes -= kept.bytes.len();
		kept.asked.same_file(asked).then_some(kept)
	}
}

/// What a `media` node's file held when the node named it ([`snap`]), or
/// what its slot showed when it went ([`SurfaceMedia::keep`]): its next
/// slot shows it instead of reading the file.
struct Kept {
	/// The pane.
	pane:  u64,
	/// The surface.
	key:   SurfaceId,
	/// The node.
	node:  String,
	/// What the node asked for.
	asked: Asked,
	/// The file, as it resolved then.
	file:  FileRef,
	/// The bytes.
	bytes: Arc<[u8]>,
}

/// A file a `media` node named, read for its slot to show later
/// ([`snap`]): a [`Kept`] once read.
struct Snap {
	/// Its id ([`owns`]): file answers come under it.
	id:    u64,
	/// The pane.
	pane:  u64,
	/// The surface.
	key:   SurfaceId,
	/// The node.
	node:  String,
	/// What the node asked for.
	asked: Asked,
	/// The file, resolved when named.
	file:  FileRef,
}

/// What a `media` node asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Asked {
	/// The file, as the program wrote it.
	path: String,
	/// The git object to show instead of the file on disk.
	rev:  Option<String>,
	/// The pan/zoom group.
	link: Option<String>,
}

impl Asked {
	/// Whether `other` names the same file (and revision) as this.
	fn same_file(&self, other: &Self) -> bool {
		self.path == other.path && self.rev == other.rev
	}
}

/// Where a viewer's load stands.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Load {
	/// The file's hub is asked what it is.
	Stat,
	/// Its bytes are read, or its local copy streamed.
	Read,
	/// The repository holding this directory is found.
	Finding(Place),
	/// Git object `ticket` is read in repository `root`.
	Blob {
		/// The repository.
		root:   Place,
		/// [`stencil_git::repo::RepoSession::read_blob`]'s ticket.
		ticket: u64,
	},
	/// Shown: the file, or a card saying why not.
	Done,
	/// A card says why not, read while the file's host was out of reach
	/// (its link down): it loads again once the host is back
	/// (tern-sdk#561).
	Down,
}

/// One `media` node's viewer.
struct Hosted {
	/// Its id ([`owns`]).
	id:     u64,
	/// The pane.
	pane:   u64,
	/// The surface.
	key:    SurfaceId,
	/// The node.
	node:   String,
	/// The viewer on the surface's `div.sf-media` slot.
	view:   MediaHandle,
	/// What the node asked for.
	asked:  Asked,
	/// The file resolved (`None`: it could not be).
	file:   Option<FileRef>,
	/// The pan/zoom group it joined.
	link:   Option<Link>,
	/// Bumped by every load: a stat answer of an earlier one is ignored.
	epoch:  u64,
	/// Where the load stands.
	load:   Load,
	/// The local copy an external file shows from (a remote file, a git
	/// revision), removed with it.
	copy:   Option<LocalCopy>,
	/// The repository a `rev` was read from (its model's siblings are).
	root:   Option<Place>,
	/// Sibling files asked of that repository: ticket and asked path.
	assets: Vec<(u64, String)>,
	/// The bytes it shows (read whole, or a revision's), which its node's
	/// next slot shows when this one goes ([`SurfaceMedia::keep`]).
	shot:   Option<Arc<[u8]>>,
}

impl Hosted {
	/// The file's path as decoders, menus and cards name it.
	fn label(&self) -> String {
		self
			.file
			.as_ref()
			.map_or_else(|| self.asked.path.clone(), |f| f.path.to_string_lossy().into_owned())
	}
}

/// Shows file `path` (git object `rev` of it, when given) in a viewer
/// mounted into slot `el` of `media` node `node` of surface `key` of pane
/// `pane`, joining pan/zoom group `link`.
///
/// A slot already showing a viewer shows the new file in it; a new slot
/// element gets a new viewer, which shows what the node's last slot kept
/// when that was the same file.
#[expect(clippy::too_many_arguments, reason = "one Output::Media's fields")]
pub fn mount(
	app: &mut Tern,
	pane: u64,
	key: SurfaceId,
	node: String,
	el: NodeId,
	path: String,
	rev: Option<String>,
	link: Option<String>,
) {
	// An off-screen slot can be mounted and retired before its queued
	// outputs reach the window. Its following Unmedia still releases the
	// previous lease, but there is no viewer to create here.
	if !app.ui.contains(el) {
		return;
	}
	let asked = Asked { path, rev, link };
	let at = app
		.surface_media
		.hosted
		.iter()
		.position(|h| h.pane == pane && h.key == key && h.node == node);
	let (at, kept) = match at {
		Some(at) if app.surface_media.hosted[at].view.root() == el => {
			let h = &app.surface_media.hosted[at];
			if h.asked == asked {
				return;
			}
			let same_file = h.asked.same_file(&asked);
			let hosted = &mut app.surface_media.hosted;
			if hosted[at].asked.link != asked.link {
				let link = shared(hosted, pane, key, asked.link.as_deref());
				hosted[at]
					.view
					.with(&mut app.ui, |doc, view| view.link(doc, link.as_ref()));
				hosted[at].link = link;
			}
			hosted[at].asked = asked;
			if same_file {
				return;
			}
			(at, None)
		},
		at => {
			if let Some(at) = at {
				let gone = app.surface_media.hosted.swap_remove(at);
				if keeps(app, pane, key) {
					app.surface_media.keep(&gone);
				}
				release(app, gone);
			}
			// Mounted while its file is read ahead: it reads the file itself.
			drop_snaps(app, |s| s.pane == pane && s.key == key && s.node == node);
			let kept = app.surface_media.take(pane, key, &node, &asked);
			(add(app, pane, key, node, el, asked), kept)
		},
	};
	tracing::debug!(
		id = app.surface_media.hosted[at].id,
		pane,
		path = %app.surface_media.hosted[at].asked.path,
		kept = kept.is_some(),
		"surface media mounted"
	);
	match kept {
		Some(kept) => restore(app, at, kept),
		None => load(app, at),
	}
}

/// Whether surface `key` of pane `pane` keeps what its slots showed
/// ([`Kept`]): it is still there, and not a screen surface (an app's live
/// view, whose slots read their file again when they remount).
fn keeps(app: &Tern, pane: u64, key: SurfaceId) -> bool {
	app.session
		.pane(pane)
		.and_then(Pane::navigable)
		.and_then(|term| term.screen().surfaces().get(key))
		.is_some_and(|s| s.mode() != SurfaceMode::Screen)
}

/// The link of group `name` among pane `pane`'s surface `key`'s viewers
/// (a new one when none joined it yet); `None` without a group.
fn shared(hosted: &[Hosted], pane: u64, key: SurfaceId, name: Option<&str>) -> Option<Link> {
	let name = name?;
	Some(
		hosted
			.iter()
			.filter(|h| h.pane == pane && h.key == key && h.asked.link.as_deref() == Some(name))
			.find_map(|h| h.link.clone())
			.unwrap_or_default(),
	)
}

#[derive(Clone, Copy)]
struct Expand;

/// The controls slot stays mounted across file changes. Its contents belong
/// to the editor; changing the caption must not interrupt a zoom or drag.
fn toolbar(
	ui: &mut Document,
	el: NodeId,
	caption: Option<(&Asked, Option<&FileRef>, bool)>,
) -> Option<NodeId> {
	let mut tools = None;
	ui!(patch ui, el =>
		<div>
			if let Some((asked, file, picture)) = caption {
				<div class="tn-smedia-bar"
					title={file.map_or_else(|| std::borrow::Cow::Borrowed(asked.path.as_str()), |f| f.path.to_string_lossy())}>
					<span class="tn-smedia-name">{file.map_or(asked.path.as_str(), FileRef::name)}</span>
					<span class="tn-smedia-rev" class:on={asked.rev.is_some()}>{asked.rev.as_deref().unwrap_or_default()}</span>
					<span ref={&mut tools} class="tn-smedia-tools"/>
					<button class="icon-btn tn-smedia-full" class:off={!picture}
						title={tr!("stage.surface_media.expand")} aria-label={tr!("stage.surface_media.expand_image")}
						on:pointerdown={|_, ev| ev.stop()} on:click={Expand}><i:expand/></button>
				</div>
			}
		</div>
	);
	tools
}

/// Mounts a new viewer for `asked` into slot `el`; its index.
fn add(app: &mut Tern, pane: u64, key: SurfaceId, node: String, el: NodeId, asked: Asked) -> usize {
	let headless = app.session.ephemeral();
	let waker = app.service_wake(Capability::Files);
	let Tern { ui, surface_media, .. } = app;
	let id = surface_media.next_id();
	let tools = toolbar(ui, el, Some((&asked, None, false))).expect("mounted media tools");
	ui.on_action::<Expand>(el, move |doc, _| {
		super::defer(doc, move |app| {
			expand(app, id);
		});
		true
	});
	ui.provide(el, EditorPolicy {
		waker: Some(std::rc::Rc::new(move |_, _| waker.clone())),
		view_image: Some(std::rc::Rc::new(move |doc, _| {
			super::defer(doc, move |app| {
				expand(app, id);
			});
			true
		})),
		video_focus: Some(VideoFocus {
			large:  false,
			toggle: std::rc::Rc::new(move |doc, _| {
				super::defer(doc, move |app| {
					expand_video(app, id);
				});
				true
			}),
		}),
		..EditorPolicy::default()
	});
	ui.on_action::<EditorAction>(el, move |doc, action| match action {
		EditorAction::Asset(path) => {
			let path = path.clone();
			super::defer(doc, move |app| asset(app, id, &path));
			true
		},
		EditorAction::CopyText(text) => {
			doc.copy(text.clone());
			true
		},
		EditorAction::CopyImage(data) => {
			let data = data.clone();
			super::defer(doc, move |app| {
				app.system.set_clipboard(data);
			});
			true
		},
		EditorAction::Menu { x, y, at: stencil_code::MenuContext::Image { pixel } } => {
			let (x, y, pixel) = (*x, *y, pixel.is_some());
			super::defer(doc, move |app| menu(app, id, x, y, pixel));
			true
		},
		EditorAction::Feel(feel) => {
			let feel = *feel;
			super::defer(doc, move |app| super::file::code_host::feel(app, feel));
			true
		},
		_ => false,
	});
	let link = shared(&surface_media.hosted, pane, key, asked.link.as_deref());
	let mut raw_view = MediaView::new(el, tools).with_headless(headless);
	raw_view.link(ui, link.as_ref());
	let view = MediaHandle::mount_view(ui, raw_view);
	surface_media.hosted.push(Hosted {
		id,
		pane,
		key,
		node,
		view,
		asked,
		file: None,
		link,
		epoch: 0,
		load: Load::Done,
		copy: None,
		root: None,
		assets: Vec::new(),
		shot: None,
	});
	surface_media.hosted.len() - 1
}

/// Drops the viewer of `media` node `node` of surface `key` of pane
/// `pane`, whose slot went, keeping what it showed ([`Kept`]).
pub fn unmount(app: &mut Tern, pane: u64, key: SurfaceId, node: String) {
	let Some(at) = app
		.surface_media
		.hosted
		.iter()
		.position(|h| h.pane == pane && h.key == key && h.node == node)
	else {
		return;
	};
	let gone = app.surface_media.hosted.swap_remove(at);
	tracing::debug!(id = gone.id, pane, "surface media unmounted");
	if keeps(app, pane, key) {
		app.surface_media.keep(&gone);
	}
	release(app, gone);
}

/// Forgets what the slots of surface `key` of pane `pane` kept: the
/// surface is gone.
pub fn forget(app: &mut Tern, pane: u64, key: SurfaceId) {
	app.surface_media
		.forget_kept(|k| k.pane == pane && k.key == key);
	drop_snaps(app, |s| s.pane == pane && s.key == key);
}

/// Drops the viewers, and what slots kept, of every pane not in `alive`
/// (closed panes drop their surface views without telling each slot).
pub fn keep_panes(app: &mut Tern, alive: &[u64]) {
	app.surface_media.forget_kept(|k| !alive.contains(&k.pane));
	drop_snaps(app, |s| !alive.contains(&s.pane));
	while let Some(at) = app
		.surface_media
		.hosted
		.iter()
		.position(|h| !alive.contains(&h.pane))
	{
		let gone = app.surface_media.hosted.swap_remove(at);
		release(app, gone);
	}
}

/// Unmounts `gone`'s viewer (textures, web view, nodes), stops its reads
/// and removes its local copy.
fn release(app: &mut Tern, gone: Hosted) {
	file::cancel_fetches(app, gone.id);
	cancel_blobs(app, blobs(&gone));
	let Hosted { view, copy, .. } = gone;
	view.unmount(&mut app.ui);
	if app.ui.contains(view.root()) {
		toolbar(&mut app.ui, view.root(), None);
	}
	drop(copy);
}

/// The answers `h` still waits for from a repository: its root and their
/// tickets.
fn blobs(h: &Hosted) -> Option<(Place, Vec<u64>)> {
	let tickets = h.assets.iter().map(|(t, _)| *t);
	match &h.load {
		Load::Blob { root, ticket } => Some((root.clone(), tickets.chain([*ticket]).collect())),
		_ => h.root.clone().map(|root| (root, tickets.collect())),
	}
}

/// Drops answers ([`blobs`]) nobody waits for any more, so the repository
/// does not keep them.
fn cancel_blobs(app: &mut Tern, blobs: Option<(Place, Vec<u64>)>) {
	let Some((root, tickets)) = blobs else {
		return;
	};
	if let Some(repo) = app.session.repos.get_mut(&root) {
		for ticket in tickets {
			repo.cancel_blob(ticket);
		}
	}
}

/// The host and directory paths of pane `pane` resolve against: its
/// host, or the attached host its shell's directory is on.
pub(super) fn place(app: &Tern, pane: u64) -> Result<(HostId, PathBuf), String> {
	let p = app
		.session
		.pane(pane)
		.ok_or_else(|| tr!("stage.surface_media.its_pane_closed").into_owned())?;
	let Some(name) = p.dir.host.as_deref() else {
		return Ok((hosts::host_of(pane), p.dir.path.clone()));
	};
	let attached = app.session.hosts();
	attached
		.iter()
		.find(|host| hosts::names_machine_of(attached, host.id, name))
		.map(|host| (host.id, p.dir.path.clone()))
		.ok_or_else(|| {
			tr!(
				"stage.surface_media.it_is_on_which_is_not_attached",
				name = AsRef::<str>::as_ref(&name),
			)
		})
}

/// (Re)loads viewer `at`'s file: resolves it, then asks its hub or its
/// repository (see the module docs).
fn load(app: &mut Tern, at: usize) {
	let id = app.surface_media.hosted[at].id;
	file::cancel_fetches(app, id);
	cancel_blobs(app, blobs(&app.surface_media.hosted[at]));
	let resolved = place(app, app.surface_media.hosted[at].pane);
	let Tern { ui, surface_media, .. } = app;
	let h = &mut surface_media.hosted[at];
	h.epoch += 1;
	h.copy = None;
	h.root = None;
	h.assets.clear();
	h.shot = None;
	h.load = Load::Done;
	let file = match resolved {
		Ok(_) if h.asked.path.is_empty() => {
			Err(tr!("stage.surface_media.the_node_names_no_file").into_owned())
		},
		Ok((host, cwd)) => {
			Ok(FileRef { host, path: file::resolve_at(host, Path::new(&h.asked.path), || cwd) })
		},
		Err(why) => Err(why),
	};
	let picture = h.view.get(ui).and_then(MediaView::picture).is_some();
	toolbar(ui, h.view.root(), Some((&h.asked, file.as_ref().ok(), picture)));
	let file = match file {
		Ok(file) => file,
		Err(why) => {
			h.file = None;
			card(app, id, Icon::Warn, &tr!("stage.surface_media.can_t_show_this_file"), &why);
			return;
		},
	};
	h.file = Some(file.clone());
	if h.asked.rev.is_some() {
		let dir = Place::new(file.host, file.dir());
		open_repo(app, id, dir);
		return;
	}
	h.load = Load::Stat;
	let epoch = h.epoch;
	file::stat(app, &file, move |app, stat| stated(app, id, epoch, stat));
}

/// Reads the file `named` names (a `media` node of pane `pane`) as it is
/// now, for the node's slot to show when it mounts ([`Kept`]), however long
/// after: its pane out of sight, its item scrolled away. Neither a git
/// revision (it never changes) nor a screen surface's file (its slots read
/// it again) is read, nor one a mounted slot shows (it reads it itself).
fn snap(app: &mut Tern, pane: u64, named: NamedMedia) {
	let NamedMedia { surface: key, node, path, rev } = named;
	if rev.is_some() || !keeps(app, pane, key) {
		return;
	}
	drop_snaps(app, |s| s.pane == pane && s.key == key && s.node == node);
	let shown = app
		.surface_media
		.hosted
		.iter()
		.any(|h| h.pane == pane && h.key == key && h.node == node);
	if shown {
		return;
	}
	let Ok((host, cwd)) = place(app, pane) else {
		return;
	};
	let file = FileRef { host, path: file::resolve_at(host, Path::new(&path), || cwd) };
	let id = app.surface_media.next_id();
	let asked = Asked { path, rev: None, link: None };
	app.surface_media
		.snaps
		.push(Snap { id, pane, key, node, asked, file: file.clone() });
	file::stat(app, &file, move |app, stat| snap_stated(app, id, &stat));
}

/// The hub said what snapshot `id`'s file is: read whole when a viewer
/// would read it whole (not shown from disk, not too large), else dropped.
fn snap_stated(app: &mut Tern, id: u64, stat: &Result<wire::Stat, wire::Error>) {
	let Some(snap) = app.surface_media.snaps.iter().find(|s| s.id == id) else {
		return;
	};
	if !matches!(stat, Ok(s) if s.kind == wire::EntryKind::File && s.size <= FULL) {
		drop_snaps(app, |s| s.id == id);
		return;
	}
	let file = snap.file.clone();
	inspect(app, id, &file);
}

/// Drops the snapshots `which` picks and their reads under way; whether
/// there were any.
fn drop_snaps(app: &mut Tern, which: impl Fn(&Snap) -> bool) -> bool {
	let ids: Vec<u64> = app
		.surface_media
		.snaps
		.extract_if(.., |s| which(s))
		.map(|s| s.id)
		.collect();
	for &id in &ids {
		file::cancel_fetches(app, id);
	}
	!ids.is_empty()
}

/// Shows `kept` in new viewer `at`: what its node's file held when named,
/// or what its last slot showed, as resolved and read then.
fn restore(app: &mut Tern, at: usize, kept: Kept) {
	let Tern { ui, surface_media, .. } = app;
	let h = &mut surface_media.hosted[at];
	toolbar(ui, h.view.root(), Some((&h.asked, Some(&kept.file), false)));
	h.file = Some(kept.file);
	let id = h.id;
	show_bytes(app, id, &kept.bytes);
}

/// Viewer `id`'s index.
fn find(app: &Tern, id: u64) -> Option<usize> {
	app.surface_media.hosted.iter().position(|h| h.id == id)
}

/// Shows `media` in viewer `id`.
fn show(app: &mut Tern, id: u64, media: Media<'_>) {
	let waker = app.service_wake(Capability::Files);
	let Tern { ui, surface_media, .. } = app;
	let Some(h) = surface_media.hosted.iter_mut().find(|h| h.id == id) else {
		return;
	};
	h.load = Load::Done;
	let name = h.label();
	h.view.with(ui, |ui, view| {
		view.show(ui, media, &name, &waker);
		toolbar(ui, h.view.root(), Some((&h.asked, h.file.as_ref(), view.picture().is_some())));
	});
}

/// Opens viewer `id`'s video in the lightbox, going on from where it is
/// and pausing it here (its player's full-screen button and `f`); whether
/// one showed.
fn expand_video(app: &mut Tern, id: u64) -> bool {
	let Some(h) = app.surface_media.hosted.iter().find(|h| h.id == id) else {
		return false;
	};
	let Some(video) = h.view.get(&app.ui).and_then(MediaView::video) else {
		return false;
	};
	let Some(from) = video.get(&app.ui).and_then(VideoView::handoff) else {
		return false;
	};
	let name = h.file.as_ref().map_or_default(|f| f.name().to_owned());
	video.with(&mut app.ui, |_, v| v.pause());
	lightbox::open_video(app, from, name, video);
	true
}

/// Opens viewer `id`'s picture in the lightbox (its Expand button, and
/// `EditorPolicy::view_image` for a double-click on it); whether one showed
/// to open.
pub fn expand(app: &mut Tern, id: u64) -> bool {
	let Some(h) = app.surface_media.hosted.iter().find(|h| h.id == id) else {
		return false;
	};
	let Some(bytes) = h.view.get(&app.ui).and_then(MediaView::picture).cloned() else {
		return false;
	};
	let shot = Shot {
		bytes,
		name: h.file.as_ref().map_or_default(|f| f.name().to_owned()),
		href: None,
		source: None,
	};
	lightbox::open(app, vec![shot], 0);
	true
}

/// Shows a card in viewer `id`.
fn card(app: &mut Tern, id: u64, icon: Icon, title: &str, detail: &str) {
	show(app, id, Media::Card { icon: icon.any(), title, detail });
}

/// The hub said what viewer `id`'s file is (for load `epoch`): an external
/// file shows from disk or streams to a local copy, anything else small
/// enough is read whole.
fn stated(app: &mut Tern, id: u64, epoch: u64, stat: Result<wire::Stat, wire::Error>) {
	let Some(at) = find(app, id) else {
		return;
	};
	let h = &mut app.surface_media.hosted[at];
	if h.epoch != epoch || h.load != Load::Stat {
		return;
	}
	let Some(file) = h.file.clone() else {
		return;
	};
	match stat {
		Ok(stat) if stat.kind == wire::EntryKind::File => {},
		Ok(stat) => {
			let why = if stat.kind == wire::EntryKind::Dir {
				wire::Error::Directory
			} else {
				wire::Error::NotFile
			};
			unread(app, id, &why);
			return;
		},
		Err(error) => {
			unread(app, id, &error);
			return;
		},
	};
	h.load = Load::Read;
	inspect(app, id, &file);
}

/// Both snapshots and mounted slots inspect the same bounded prefix before
/// deciding whether the file belongs in memory or in a native player.
fn inspect(app: &mut Tern, id: u64, file: &FileRef) {
	let target = file.clone();
	let owner = file::ReadOwner::Viewer(id);
	file::inspect(app, owner, file, move |app, read| {
		let (head, size) = match read {
			Ok(read) => read,
			Err(err) => return unread(app, id, &err),
		};
		let kind = stencil_editor::sniff(&target.path, &head);
		let source = ReadFrom::here(target.host, false, kind);
		if prefers_disk(kind) {
			if drop_snaps(app, |s| s.id == id) {
				return;
			}
			match source {
				ReadFrom::Disk => return show(app, id, Media::on_disk(kind, &target.path)),
				ReadFrom::Nowhere => return not_in_browser(app, id),
				ReadFrom::Copy => {
					return file::stream_copy(
						app,
						owner,
						&target,
						head,
						size,
						move |app, copy| match copy {
							Ok(copy) => copied(app, id, kind, copy),
							Err(err) => unread(app, id, &err),
						},
					);
				},
				ReadFrom::Memory => {},
			}
		}
		let limit = if source == ReadFrom::Memory {
			file::WEB_VIDEO_MAX
		} else {
			FULL
		};
		if size > limit {
			if !drop_snaps(app, |s| s.id == id) {
				too_large(app, id, size, limit);
			}
		} else if head.len() as u64 >= size {
			fetched(app, id, Arc::from(head));
		} else {
			file::read_through(app, owner, &target, head, size, move |app, read| match read {
				Ok((bytes, _)) => fetched(app, id, Arc::from(bytes)),
				Err(err) => unread(app, id, &err),
			});
		}
	});
}

/// Which viewers prefer a local path when the platform has one.
const fn prefers_disk(kind: Kind) -> bool {
	matches!(kind, Kind::External | Kind::Audio | Kind::Video)
}

/// The card for a format that needs a native file reader or player.
fn not_in_browser(app: &mut Tern, id: u64) {
	card(
		app,
		id,
		Icon::File,
		&tr!("stage.surface_media.no_preview"),
		&tr!("stage.surface_media.files_on_the_host_don_t_open"),
	);
}

/// The "Too large" card for a file of `size` bytes.
fn too_large(app: &mut Tern, id: u64, size: u64, limit: u64) {
	let detail = tr!(
		"stage.surface_media.is_over_the_a_viewer_reads",
		human_size_size = human_size(size),
		human_size_full = human_size(limit),
	);
	card(app, id, Icon::Warn, &tr!("stage.surface_media.too_large"), &detail);
}

/// Viewer `id`'s file could not be read (`error`): a card says why.
pub fn unread(app: &mut Tern, id: u64, error: &wire::Error) {
	// A snapshot's file that cannot be read leaves its slot to say why.
	if drop_snaps(app, |s| s.id == id) {
		return;
	}
	let Some(at) = find(app, id) else {
		return;
	};
	let h = &mut app.surface_media.hosted[at];
	if let Some(file) = &h.file
		&& !app.files.reaches(file.host)
	{
		h.load = Load::Down;
	}
	let path = h.label();
	tracing::debug!(id, path, error = %error, "surface media unread");
	match error {
		wire::Error::NotFound => {
			card(app, id, Icon::File, &tr!("stage.surface_media.not_found"), &path);
		},
		wire::Error::Directory => card(
			app,
			id,
			Icon::Folder,
			&tr!("stage.surface_media.no_preview"),
			&tr!("stage.surface_media.a_folder"),
		),
		other => card(
			app,
			id,
			Icon::Warn,
			&tr!("stage.surface_media.can_t_read_the_file"),
			&other.to_string(),
		),
	}
}

/// Viewer or snapshot `id`'s file arrived whole.
fn fetched(app: &mut Tern, id: u64, bytes: Arc<[u8]>) {
	if let Some(at) = app.surface_media.snaps.iter().position(|s| s.id == id) {
		let Snap { pane, key, node, asked, file, .. } = app.surface_media.snaps.swap_remove(at);
		app.surface_media
			.hold(Kept { pane, key, node, asked, file, bytes });
		return;
	}
	if find(app, id).is_some_and(|at| app.surface_media.hosted[at].load == Load::Read) {
		show_bytes(app, id, &bytes);
	}
}

/// Viewer `id`'s remote external file finished streaming to `copy`.
fn copied(app: &mut Tern, id: u64, kind: Kind, copy: LocalCopy) {
	let Some(at) = find(app, id) else {
		return;
	};
	let path = copy.path().to_path_buf();
	app.surface_media.hosted[at].copy = Some(copy);
	show(app, id, Media::on_disk(kind, &path));
}

/// Shows `bytes`, viewer `id`'s file (or revision), as its content says: an
/// external file from disk here, else from a local copy of the bytes.
fn show_bytes(app: &mut Tern, id: u64, bytes: &Arc<[u8]>) {
	let Some(at) = find(app, id) else {
		return;
	};
	let h = &mut app.surface_media.hosted[at];
	let Some(file) = h.file.clone() else {
		return;
	};
	let kind = stencil_editor::sniff(&file.path, &bytes[..bytes.len().min(SNIFF_LEN)]);
	let source = if prefers_disk(kind) {
		ReadFrom::here(file.host, h.asked.rev.is_some(), kind)
	} else {
		ReadFrom::Memory
	};
	match source {
		ReadFrom::Disk => return show(app, id, Media::on_disk(kind, &file.path)),
		ReadFrom::Nowhere => return not_in_browser(app, id),
		ReadFrom::Memory => {
			if kind == Kind::Video {
				if bytes.len() as u64 > file::WEB_VIDEO_MAX {
					return too_large(app, id, bytes.len() as u64, file::WEB_VIDEO_MAX);
				}
				return show(app, id, Media::VideoBytes(bytes));
			}
			h.shot = Some(Arc::clone(bytes));
			return show(app, id, Media::of(kind, bytes, None));
		},
		ReadFrom::Copy => {},
	}
	let name = file
		.path
		.file_name()
		.map_or_else(|| std::ffi::OsString::from("file"), ToOwned::to_owned);
	h.copy = None;
	h.load = Load::Read;
	h.shot = Some(Arc::clone(bytes));
	let bytes = Arc::clone(bytes);
	file::worker_io(
		app,
		file::ReadOwner::Viewer(id),
		move || LocalCopy::write(id, &name, &bytes),
		move |app, result| match result {
			Ok(copy) => copied(app, id, kind, copy),
			Err(error) => unread(app, id, &wire::Error::Io(error.to_string())),
		},
	);
}

/// Opens the repository holding `dir` for viewer `id`'s `rev`: reads the
/// object once it is open, waits while it is found ([`poll`]).
fn open_repo(app: &mut Tern, id: u64, dir: Place) {
	match app.session.repos.open(&dir) {
		Opening::Open(root) => read_blob(app, id, root),
		Opening::Finding => {
			if let Some(at) = find(app, id) {
				app.surface_media.hosted[at].load = Load::Finding(dir);
			}
		},
		Opening::Failed(why) => {
			card(app, id, Icon::Folder, &tr!("stage.surface_media.not_in_a_git_repository"), &why);
		},
	}
}

/// `path` relative to repository `root`, `/`-separated as git names it;
/// `None` outside it.
fn in_repo(root: &Place, path: &Path) -> Option<String> {
	let rel = file::normalize(path.strip_prefix(&root.root).ok()?);
	let parts: Vec<String> = rel
		.components()
		.map(|c| match c {
			std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
			_ => None,
		})
		.collect::<Option<_>>()?;
	Some(parts.join("/"))
}

/// Reads `<rev>:<path>` of viewer `id`'s file from repository `root`.
fn read_blob(app: &mut Tern, id: u64, root: Place) {
	let Some(at) = find(app, id) else {
		return;
	};
	let h = &app.surface_media.hosted[at];
	let (Some(file), Some(rev)) = (h.file.as_ref(), h.asked.rev.as_deref()) else {
		return;
	};
	let Some(rel) = in_repo(&root, &file.path) else {
		let detail = tr!(
			"stage.surface_media.is_outside",
			file_path_display = stencil_i18n::Arg::display(&(file.path.display())),
			root_root_display = stencil_i18n::Arg::display(&(root.root.display())),
		);
		card(app, id, Icon::Folder, &tr!("stage.surface_media.not_in_the_repository"), &detail);
		return;
	};
	let spec = format!("{rev}:{rel}");
	let Some(repo) = app.session.repos.get_mut(&root) else {
		card(
			app,
			id,
			Icon::Warn,
			&tr!("stage.surface_media.can_t_read_the_file"),
			&tr!("stage.surface_media.the_repository_closed"),
		);
		return;
	};
	tracing::debug!(id, spec, "surface media reads a revision");
	let ticket = repo.read_blob(spec);
	let h = &mut app.surface_media.hosted[at];
	h.root = Some(root.clone());
	h.load = Load::Blob { root, ticket };
}

/// Git object `blob` of viewer `id` arrived.
fn arrived(app: &mut Tern, id: u64, blob: Blob) {
	let rev = find(app, id)
		.and_then(|at| app.surface_media.hosted[at].asked.rev.clone())
		.unwrap_or_default();
	match blob {
		Blob::Bytes { bytes, .. } => show_bytes(app, id, &bytes),
		Blob::Missing => {
			let path = find(app, id).map(|at| app.surface_media.hosted[at].label());
			let detail = tr!(
				"stage.surface_media.at",
				path_unwrap_or_default = stencil_i18n::Arg::display(&(path.unwrap_or_default())),
				rev = stencil_i18n::Arg::display(&rev),
			);
			card(app, id, Icon::File, &tr!("stage.surface_media.not_found"), &detail);
		},
		Blob::TooLarge { size } => too_large(app, id, size, FULL),
		Blob::LfsMissing { oid, size } => {
			let short = oid.get(..10).unwrap_or(&oid);
			let detail = tr!(
				"stage.surface_media.git_lfs_pull_fetches_it",
				short = AsRef::<str>::as_ref(&short),
				human_size_size = human_size(size),
			);
			card(app, id, Icon::Database, &tr!("stage.surface_media.lfs_object_not_fetched"), &detail);
		},
		Blob::Failed(why) => {
			card(app, id, Icon::Warn, &tr!("stage.surface_media.can_t_read_the_file"), &why);
		},
	}
}

/// Reads the files frames named ([`snap`]) and takes what the repositories
/// answered: found repositories, read objects and model siblings (after
/// [`crate::session::Session::poll`], which drains them).
pub fn poll(app: &mut Tern) {
	for (pane, named) in app.session.out.take_named_media() {
		snap(app, pane, named);
	}
	let waiting: Vec<(u64, Load, bool)> = app
		.surface_media
		.hosted
		.iter()
		.filter(|h| {
			matches!(h.load, Load::Finding(_) | Load::Blob { .. } | Load::Down) || !h.assets.is_empty()
		})
		.map(|h| (h.id, h.load.clone(), !h.assets.is_empty()))
		.collect();
	for (id, state, assets) in waiting {
		match state {
			Load::Finding(dir) => match app.session.repos.open(&dir) {
				Opening::Open(root) => read_blob(app, id, root),
				Opening::Finding => {},
				Opening::Failed(why) => {
					card(
						app,
						id,
						Icon::Folder,
						&tr!("stage.surface_media.not_in_a_git_repository"),
						&why,
					);
				},
			},
			Load::Blob { root, ticket } => match app.session.repos.get_mut(&root) {
				// Closed while it read: open it again.
				None => {
					if let Some(at) = find(app, id) {
						load(app, at);
					}
				},
				Some(repo) => {
					if let Some(blob) = repo.take_blob(ticket) {
						arrived(app, id, blob);
					}
				},
			},
			Load::Down => {
				if let Some(at) = find(app, id)
					&& app.surface_media.hosted[at]
						.file
						.as_ref()
						.is_some_and(|f| app.files.reaches(f.host))
				{
					load(app, at);
				}
			},
			_ => {},
		}
		if assets {
			poll_assets(app, id);
		}
	}
}

/// Hands viewer `id`'s model the sibling files its repository answered.
fn poll_assets(app: &mut Tern, id: u64) {
	let Some(at) = find(app, id) else {
		return;
	};
	let Tern { ui, session, surface_media, .. } = app;
	let h = &mut surface_media.hosted[at];
	let repo = h.root.as_ref().and_then(|root| session.repos.get_mut(root));
	let mut answers = Vec::new();
	match repo {
		None => {
			answers.extend(h.assets.drain(..).map(|(_, path)| {
				(path, Err(tr!("stage.surface_media.the_repository_closed").into_owned()))
			}));
		},
		Some(repo) => h.assets.retain(|(ticket, path)| {
			let Some(blob) = repo.take_blob(*ticket) else {
				return true;
			};
			let answer = match blob {
				Blob::Bytes { bytes, .. } => Ok(bytes),
				Blob::Missing => Err(tr!("stage.surface_media.not_in_this_revision").into_owned()),
				Blob::TooLarge { size } => {
					Err(tr!("stage.surface_media.too_large_2", human_size_size = human_size(size),))
				},
				Blob::LfsMissing { .. } => {
					Err(tr!("stage.surface_media.lfs_object_not_fetched").into_owned())
				},
				Blob::Failed(why) => Err(why),
			};
			answers.push((path.clone(), answer));
			false
		}),
	}
	for (path, answer) in answers {
		h.view.with(ui, |ui, view| view.asset(ui, &path, answer));
	}
}

/// Advances every viewer (decodes landing, camera motion, linked pictures
/// moving together, models parsing); whether frames are needed.
pub fn tick(app: &mut Tern) -> bool {
	let Tern { ui, surface_media, .. } = app;
	if surface_media.hosted.is_empty() {
		return false;
	}
	let now = ui.now;
	// The frame's list of viewers: on the stack for the usual handful.
	let handles: SmallVec<[MediaHandle; 8]> = surface_media.hosted.iter().map(|h| h.view).collect();
	media::tick_handles(ui, &handles, now)
}

/// Viewer `id`'s model asks for sibling file `path` (relative to the
/// model's directory): read on the same host, or from the same revision.
pub fn asset(app: &mut Tern, id: u64, path: &str) {
	let Some(at) = find(app, id) else {
		return;
	};
	let h = &app.surface_media.hosted[at];
	let Some(file) = h.file.as_ref() else {
		return;
	};
	let sibling = file::normalize(&file.dir().join(path));
	if h.asked.rev.is_none() {
		let sibling = FileRef { host: file.host, path: sibling };
		file::fetch_asset(app, id, &sibling, path);
		return;
	}
	let (Some(root), Some(rev)) = (h.root.clone(), h.asked.rev.as_deref()) else {
		return;
	};
	let answer = match in_repo(&root, &sibling) {
		None => Err(tr!("stage.surface_media.outside_the_repository").into_owned()),
		Some(rel) => {
			let spec = format!("{rev}:{rel}");
			match app.session.repos.get_mut(&root) {
				Some(repo) => Ok(repo.read_blob(spec)),
				None => Err(tr!("stage.surface_media.the_repository_closed").into_owned()),
			}
		},
	};
	let Tern { ui, surface_media, .. } = app;
	let h = &mut surface_media.hosted[at];
	match answer {
		Ok(ticket) => h.assets.push((ticket, path.to_owned())),
		Err(why) => {
			h.view.with(ui, |ui, view| view.asset(ui, path, Err(why)));
		},
	}
}

/// Viewer `id`'s picture's context menu at viewport (`x`, `y`); `pixel`:
/// the pointer is over the image (Copy color applies). As a git compare
/// side's.
pub fn menu(app: &mut Tern, id: u64, x: f32, y: f32, pixel: bool) {
	let Some(at) = find(app, id) else {
		return;
	};
	let el = app.surface_media.hosted[at].view.root();
	let mut items = vec![
		MenuItem::new(tr!("stage.surface_media.copy_image"))
			.lead(Icon::Copy)
			.sub(menus::spelled("cmd+c"))
			.on_click(move |doc| media::copy_image(doc, el)),
	];
	if pixel {
		items.push(
			MenuItem::new(tr!("stage.surface_media.copy_color"))
				.lead(Icon::Image)
				.sub(menus::spelled("shift+cmd+c"))
				.on_click(move |doc| media::copy_color(doc, el)),
		);
	}
	let zoom = move |icon: Icon, title: String, to: Zoom| menus::RowButton {
		icon,
		title,
		on: false,
		run: std::rc::Rc::new(move |app: &mut Tern| {
			if let Some(img) = MediaHandle::from_root(el)
				.get(&app.ui)
				.and_then(|v| v.image())
			{
				img.with(&mut app.ui, |ui, view| view.zoom(ui, to, None));
			}
		}),
	};
	items.push(MenuItem::separator());
	items.push(menus::icon_row(tr!("stage.surface_media.zoom"), Icon::ZoomIn, vec![
		zoom(
			Icon::Fit,
			format!("{}  {}", tr!("stage.surface_media.fit"), super::keymap::chord_label("cmd+0")),
			Zoom::Fit,
		),
		zoom(Icon::ZoomIn, tr!("stage.surface_media.actual_size").into_owned(), Zoom::Hundred),
	]));
	menus::open_at(app, x, y, items);
}

/// Whether every media view settled: what `media wait` waits for.
///
/// Every viewer loaded and settled (decoded, parsed with its
/// files, its page loaded; or shows a card), every file named was read
/// ahead ([`snap`]), every file a view asked to read came back
/// ([`super::surface_read`]) and every commit a view asked about was
/// looked up ([`super::surface_commit`]): what `media wait` waits for.
pub fn settled(app: &Tern) -> bool {
	lightbox::settled(app)
		&& super::surface_read::settled(app)
		&& super::surface_commit::settled(app)
		&& app.surface_media.snaps.is_empty()
		&& app.surface_media.hosted.iter().all(|h| {
			h.load == Load::Done
				&& h.assets.is_empty()
				&& h.view.get(&app.ui).is_some_and(|v| v.settled(&app.ui))
		})
}

/// The surfaces' media viewers' world commands.
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum Script {
	/// Waits until every surface media viewer, and the lightbox's picture or
	/// model, loaded and settled, and every file a surface asked to read
	/// and every commit it asked about came back.
	///
	/// Its file read and decoded, a model with its sibling files, a card
	/// shown ([`settled`], [`lightbox::settled`]).
	#[op("media wait")]
	Wait,
}

impl Script {
	/// Runs the command.
	///
	/// # Errors
	/// None so far: every form runs.
	#[cfg(native)]
	pub fn run(&self, app: &mut Tern) -> Result<Settle<Tern>, CommandError> {
		match self {
			Self::Wait => {
				app.render();
				Ok(Settle::Until { done: settled, then: SETTLED_MS })
			},
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn ids_are_their_own() {
		assert!(owns(IDS));
		assert!(owns(IDS | 0x3039));
		assert!(!owns(1 << 62), "a git compare side");
		assert!(!owns((1 << 62) + 2 * ((23 << 56) | 0x63)), "host slot 23's git side");
		assert!(!owns(0b10 << 62), "a SQLite editor");
		assert!(!owns(0b11 << 62), "a notebook editor");
		assert!(!owns(u64::MAX - 2), "the lightbox");
		assert!(!owns(7), "a block");
	}

	#[test]
	fn repository_paths() {
		let root = Place::new(0, PathBuf::from("/repo"));
		assert_eq!(in_repo(&root, Path::new("/repo/a/b.png")).as_deref(), Some("a/b.png"));
		assert_eq!(in_repo(&root, Path::new("/repo/a/../c.mtl")).as_deref(), Some("c.mtl"));
		assert_eq!(in_repo(&root, Path::new("/other/b.png")), None);
		assert_eq!(in_repo(&root, Path::new("/repo/../x")), None);
	}
}
