//! Browser extensions in browser blocks (macOS 15.4 and later): the
//! unpacked WebExtensions the user added ([`crate::webext`]) run in every
//! browser block's pages but agents' ([`stencil_platform::webext`]), each
//! with a button in the block's toolbar, left of the profile button, for
//! its action (its icon, its badge, its title in the tooltip): a press
//! performs it, its popup showing under the button.
//!
//! The window loads what the extensions folder holds when it starts and
//! whenever the folder changes (`tern browser extension add`, another
//! window), and Settings › General › Browser extensions lists them, each
//! with what it may do and a Remove button, and adds one from a folder or
//! a `.zip` ([`section`]). Headless sessions load none.

use std::{
	io,
	path::PathBuf,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

use stencil_encoding::base64::{Engine as _, STANDARD};
use stencil_i18n::tr;
use stencil_kit::{
	ToastLevel,
	browser::{BROWSER_HOST, Browser},
	prefs as kit,
};
use stencil_os::watch::TreeWatch;
use stencil_platform::webext::{self, Availability, WebExtension, WebExtensionPhase};
use stencil_ui::{
	Document, EventKind, NodeId, Sheet, Tag,
	css::{Image, Property, Value},
	sheet, ui,
};
use stencil_window::system::{DialogResult, MessageBox, MessageKind, OpenDialog, Pick};
use tern_icons::Icon;

use super::{Tern, services::Capability};
use crate::webext::Installed;

/// The extensions' buttons in browser toolbars (their rows in Settings are
/// `styles/prefs.css`'s).
const SHEET: Sheet = sheet!("../../styles/webext.css");

/// What the window keeps for the extensions, on the stage's root.
struct Extensions {
	/// The extensions folder's watch (`None`: it could not be watched).
	_watch: Option<TreeWatch>,
	/// The folder changed since the window last loaded it.
	dirty:  Arc<AtomicBool>,
	/// What the toolbars show.
	shown:  Vec<WebExtension>,
	/// Adds running on their threads answer here.
	adds:   (flume::Sender<io::Result<Installed>>, flume::Receiver<io::Result<Installed>>),
	/// Wakes the window for [`refresh`].
	wake:   stencil_thread::Wake,
}

/// Has the window run the extensions folder's extensions in its browser
/// blocks and keep them in step with the folder. Nothing headless, or where
/// extensions cannot run.
pub(in crate::view) fn install(app: &mut Tern) {
	if app.session.ephemeral() || webext::availability() != Availability::Ready {
		return;
	}
	let root = app.stage.root();
	app.subscribe(root, &[Capability::WebExtensions], refresh);
	let wake = app.service_wake(Capability::WebExtensions);
	let heard = wake.clone();
	webext::on_change(move || heard.wake());
	let dirty = Arc::new(AtomicBool::new(true));
	let watch = crate::webext::dir().ok().and_then(|dir| {
		std::fs::create_dir_all(&dir).ok()?;
		let (dirty, wake) = (Arc::clone(&dirty), wake.clone());
		stencil_os::watch::tree(&dir, Duration::from_millis(250), move |_| {
			dirty.store(true, Ordering::Release);
			wake.wake();
		})
		.inspect_err(|error| tracing::warn!(%error, "cannot watch the browser extensions"))
		.ok()
	});
	let extensions =
		Extensions { _watch: watch, dirty, shown: Vec::new(), adds: flume::unbounded(), wake };
	app.ui.set_state(root, extensions);
	refresh(app);
}

/// Reports finished adds, loads the folder again when it changed, and has
/// every toolbar (and Settings, when open) show the extensions as they are.
fn refresh(app: &mut Tern) {
	let root = app.stage.root();
	let Some(state) = app.ui.state::<Extensions>(root) else {
		return;
	};
	let done: Vec<io::Result<Installed>> = state.adds.1.try_iter().collect();
	let dirty = state.dirty.swap(false, Ordering::AcqRel) || !done.is_empty();
	for added in done {
		report(app, added);
	}
	if dirty {
		load();
	}
	let list = webext::extensions();
	let Some(state) = app.ui.state_mut::<Extensions>(root) else {
		return;
	};
	if state.shown == list {
		return;
	}
	state.shown.clone_from(&list);
	let views: Vec<Browser> = app.stage.registered_views::<Browser>().copied().collect();
	for web in views {
		if let Some(bar) = bar(&app.ui, web) {
			show(&mut app.ui, bar, &list);
		}
	}
	if super::prefs::is_open(app) {
		super::prefs::refresh(app);
	}
}

/// Runs what the extensions folder holds.
fn load() {
	let named: Vec<(String, PathBuf)> = crate::webext::installed()
		.into_iter()
		.map(|e| (e.id, e.dir))
		.collect();
	webext::set(&named);
}

/// Puts the extensions' button group in browser view `web`'s toolbar, left
/// of the profile button.
pub(in crate::view) fn dress(ui: &mut Document, web: Browser) {
	let toolbar = web.toolbar();
	let group = ui.create(Tag::Div);
	ui.add_class(group, "bw-ext");
	ui.set_attr(group, "role", "group");
	ui.set_attr(group, "aria-label", tr!("stage.webext.extensions"));
	let before = ui
		.children(toolbar)
		.iter()
		.copied()
		.find(|&n| ui.has_class(n, "kit-web-chip"));
	ui.insert_before(toolbar, group, before);
	ui.attach_component_sheets(web.root(), BROWSER_HOST, &[SHEET]);
	show(ui, group, &webext::extensions());
}

/// Browser view `web`'s button group ([`dress`]).
fn bar(ui: &Document, web: Browser) -> Option<NodeId> {
	ui.children(web.toolbar())
		.iter()
		.copied()
		.find(|&n| ui.has_class(n, "bw-ext"))
}

/// Shows a button in `group` for each running extension in `list` with an
/// action; the group hides while there is none.
fn show(ui: &mut Document, group: NodeId, list: &[WebExtension]) {
	for child in ui.children(group).to_vec() {
		ui.remove(child);
	}
	let mut any = false;
	for extension in list {
		let WebExtensionPhase::Ready(Some(action)) = &extension.phase else {
			continue;
		};
		any = true;
		let title = if action.label.is_empty() {
			&extension.name
		} else {
			&action.label
		};
		let id = extension.id.clone();
		let mut face = NodeId::default();
		let mut badge = NodeId::default();
		let button = ui!(retain ui, group =>
			<button class="icon-btn kit-web-btn bw-ext-btn"
				aria-label={title.clone()} title={title.clone()}>
				<span ref={&mut face} class="bw-ext-face" aria-hidden="true"/>
				<span ref={&mut badge} class="bw-ext-badge" aria-hidden="true"/>
			</button>
		);
		ui.set_attr(button, "disabled", !action.enabled);
		match &action.icon {
			Some(png) => {
				let mut url = String::from("data:image/png;base64,");
				STANDARD.encode_string(png, &mut url);
				ui.style(face)
					.set(Property::BackgroundImage, Value::Images([Image::Url(url.into())].into()));
			},
			None => {
				ui!(retain ui, face => <i:puzzle/>);
				ui.add_class(face, "glyph");
			},
		}
		ui.set_attr(badge, "hidden", action.badge.is_empty());
		ui.set_text(badge, &action.badge);
		// The toolbar's buttons keep their presses from what lies under them.
		ui.on_event(button, EventKind::PointerDown, |_, ev| ev.stop());
		ui.on_event(button, EventKind::Click, move |doc, ev| {
			webext::perform(&id, doc.rect(ev.current).raw());
		});
	}
	ui.set_attr(group, "hidden", !any);
}

/// Settings › General › Browser extensions: the extensions in the folder,
/// each with its version, what it may do (or how loading went) and a
/// Remove button, and Add… (macOS).
pub(in crate::view) fn section(doc: &mut Document, prefs: kit::Prefs) {
	let sec = kit::section(doc, prefs, &tr!("prefs.webext.browser_extensions"));
	let hint = match webext::availability() {
		Availability::Ready => tr!("prefs.webext.hint"),
		Availability::OldMacOs => tr!("prefs.webext.needs_macos"),
		Availability::OtherEngine => tr!("prefs.webext.needs_webkit"),
	};
	let ctl = kit::row(doc, prefs, sec, &tr!("prefs.webext.extensions"), &hint);
	kit::stack(doc, ctl);
	let installed = crate::webext::installed();
	let running = webext::extensions();
	let list = kit::EditableList::mount(doc, ctl, installed.len(), &tr!("prefs.webext.none_yet"));
	doc.set_attr(list.root, "aria-label", tr!("prefs.webext.extensions"));
	for extension in installed {
		let live = running.iter().find(|r| r.id == extension.id);
		let (meta, failed) = match live.map(|r| &r.phase) {
			None => (String::new(), false),
			Some(WebExtensionPhase::Loading) => (tr!("prefs.webext.loading").into_owned(), false),
			Some(WebExtensionPhase::Failed(why)) => (why.clone(), true),
			Some(WebExtensionPhase::Ready(_)) => {
				let may = live.map_or_else(String::new, |r| r.permissions.join(", "));
				let may = if may.is_empty() {
					tr!("prefs.webext.asks_for_nothing").into_owned()
				} else {
					may
				};
				(may, false)
			},
		};
		let row = list.row(doc, "tn-webext-row");
		let Installed { id, name, version, .. } = extension;
		ui!(patch doc, row =>
			<div class="pf-item tn-webext-row">
				<i:puzzle/>
				<span class="tn-webext-t">
					<span class="tn-webext-name" title={name.clone()}>{name.clone()}</span>
					<span class="tn-webext-v">{version}</span>
					<span class="tn-webext-meta" class:bad={failed} title={meta.clone()}>{meta}</span>
				</span>
			</div>
		);
		let title = tr!("prefs.webext.remove_name", name = name.as_str());
		kit::EditableList::action(
			doc,
			row,
			Icon::Trash,
			&title,
			&title,
			move |doc: &mut Document| {
				let (id, name) = (id.clone(), name.clone());
				super::defer(doc, move |app| ask_remove(app, id, &name));
			},
		);
	}
	kit::EditableList::add(doc, ctl, Icon::Plus, &tr!("prefs.webext.add"), |doc: &mut Document| {
		super::defer(doc, choose);
	});
}

/// Asks for an extension's folder or `.zip`, then adds it ([`add`]).
fn choose(app: &mut Tern) {
	let dialog = OpenDialog {
		title: Some(tr!("prefs.webext.add_title").into_owned()),
		button: Some(tr!("prefs.webext.add_button").into_owned()),
		pick: Pick::Both,
		..OpenDialog::default()
	};
	app.system
		.open_dialog_then(dialog, |app: &mut Tern, result| {
			if let DialogResult::Open { files, .. } = result
				&& let Some(path) = files.into_iter().next()
			{
				add(app, path);
			}
		});
}

/// Copies or unzips the extension at `path` into the folder on a thread;
/// [`refresh`] reports it and loads it.
fn add(app: &mut Tern, path: PathBuf) {
	let root = app.stage.root();
	let Some(state) = app.ui.state::<Extensions>(root) else {
		// Extensions cannot run here: add it for later all the same.
		report(app, crate::webext::add(&path));
		return;
	};
	let (answer, wake) = (state.adds.0.clone(), state.wake.clone());
	let started =
		stencil_thread::Builder::new("tern-webext-add", stencil_thread::Qos::User).spawn(move || {
			let _ = answer.send(crate::webext::add(&path));
			wake.wake();
		});
	if let Err(error) = started {
		report(app, Err(error));
	}
}

/// Says how an add went.
fn report(app: &mut Tern, added: io::Result<Installed>) {
	match added {
		Ok(added) => {
			let what = if added.version.is_empty() {
				added.name
			} else {
				format!("{} {}", added.name, added.version)
			};
			stencil_kit::toast(&mut app.ui, &tr!("prefs.webext.added", name = what.as_str()), "");
		},
		Err(error) => stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("prefs.webext.couldn_t_add"),
			&error.to_string(),
		),
	}
	if super::prefs::is_open(app) {
		super::prefs::refresh(app);
	}
}

/// Asks whether to remove extension `id` (`name`); Remove deletes its copy.
fn ask_remove(app: &mut Tern, id: String, name: &str) {
	let question = MessageBox {
		kind:     MessageKind::Warning,
		title:    Some(tr!("prefs.webext.remove_title").into_owned()),
		message:  tr!("prefs.webext.remove_message", name = name),
		detail:   Some(tr!("prefs.webext.remove_detail").into_owned()),
		buttons:  vec![tr!("prefs.webext.remove").into_owned(), tr!("stage.ask.cancel").into_owned()],
		default:  1,
		cancel:   Some(1),
		checkbox: None,
	};
	super::ask::message_box_then(app, question, move |app: &mut Tern, result| {
		if !matches!(result, DialogResult::Message { button: 0, .. }) {
			return;
		}
		if let Err(error) = crate::webext::remove(&id) {
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("prefs.webext.couldn_t_remove"),
				&error.to_string(),
			);
		}
		if let Some(state) = app.ui.state::<Extensions>(app.stage.root()) {
			state.dirty.store(true, Ordering::Release);
			refresh(app);
		} else if super::prefs::is_open(app) {
			super::prefs::refresh(app);
		}
	});
}
