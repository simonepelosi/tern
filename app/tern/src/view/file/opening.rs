//! Opening files ([`open`], [`open_from`]) and following files the tree moved
//! or trashed.

use stencil_filetype::FileType as T;

use super::*;
use crate::session::file::line_mode;

/// Opens `open` for `origin`: what became of it.
///
/// `origin` is where a person asked: the palette, the Files pane, a
/// drop, a link, the system, `tern open`, a menu): the plugins'
/// `tern.route.open` handlers decide first (a plugin block, a URL, another
/// path, or nothing more), else [`open`].
///
/// The disk finds the file's identity before this returns. A followed link,
/// whose caller can wait for the block, opens with [`open_linked`].
pub fn open_from(app: &mut Tern, mut open: Open, origin: plugins::Origin) -> Opened {
	open.file.path = resolve(app, &open.file);
	let open = match route(app, open, origin) {
		Routed::Taken(opened) => return opened,
		Routed::Here(open) => open,
		Routed::Elsewhere(mut open) => {
			open.file.path = resolve(app, &open.file);
			open
		},
	};
	open_resolved(app, open, true).into()
}

/// [`open_from`] for a followed link: its file is looked up off the window's
/// thread ([`look_up`]), and `then` hears what became of it.
pub(in crate::view) fn open_linked(
	app: &mut Tern,
	open: Open,
	then: impl FnOnce(&mut Tern, Opened) + 'static,
) {
	look_up(app, open.file.clone(), move |app, file, _| {
		open_found(app, Open { file, ..open }, then);
	});
}

/// Opens the file [`look_up`] found for a followed link, the plugins'
/// `tern.route.open` handlers deciding first; `then` hears what became of it.
pub(in crate::view) fn open_found(
	app: &mut Tern,
	open: Open,
	then: impl FnOnce(&mut Tern, Opened) + 'static,
) {
	match route(app, open, plugins::Origin::Link) {
		Routed::Taken(opened) => then(app, opened),
		Routed::Here(open) => {
			let opened = open_resolved(app, open, true).into();
			then(app, opened);
		},
		Routed::Elsewhere(open) => look_up(app, open.file.clone(), move |app, file, _| {
			let opened = open_resolved(app, Open { file, ..open }, true).into();
			then(app, opened);
		}),
	}
}

/// What the plugins' `tern.route.open` handlers made of an open.
enum Routed {
	/// They took it: nothing more to open.
	Taken(Opened),
	/// It opens as asked.
	Here(Open),
	/// It opens a path they named, whose identity is not known yet.
	Elsewhere(Open),
}

/// Asks the plugins' `tern.route.open` handlers about `open`, its file
/// identified ([`resolve`]).
fn route(app: &mut Tern, mut open: Open, origin: plugins::Origin) -> Routed {
	// A file association asks to see the file, not for another copy of
	// its tab. A different file still gets a tab of its own.
	if origin == plugins::Origin::System
		&& app
			.session
			.panes
			.iter()
			.any(|p| p.file().is_some_and(|b| b.file == open.file))
	{
		open.how = Where::Default;
	}
	let request = OpenRequest {
		path: open.file.path.to_string_lossy().into_owned(),
		line: open.line.map(|lines| lines.first),
		col: open.col,
		host: app
			.session
			.host(open.file.host)
			.map_or_default(|h| h.name.clone()),
		how: String::from(how_name(open.how)),
		origin,
	};
	match plugins::route_open(app, &request) {
		None => Routed::Here(open),
		Some(Decision::Block { kind, args }) => {
			let dir = open.file.path.parent().map(Path::to_path_buf);
			let id = app
				.session
				.routed_plugin_block(open.file.host, &kind, args, dir, open.how);
			app.render();
			Routed::Taken(id.into())
		},
		Some(Decision::Url(url)) => {
			let focus = app.session.focus_id().unwrap_or_default();
			let mods = Modifiers::default();
			let source = crate::view::LinkOrigin::InApp;
			if !crate::view::routed_link(app, focus, &url, mods, source) {
				crate::view::follow_link(app, focus, &url, mods, false, source);
			}
			Routed::Taken(Opened::Routed)
		},
		Some(Decision::Path { path, how }) => {
			open.file.path = PathBuf::from(path);
			if let Some(how) = how.and_then(|h| plugins::how(&h, app.session.focus_id())) {
				open.how = how;
			}
			Routed::Elsewhere(open)
		},
		Some(Decision::Handled) => Routed::Taken(Opened::Routed),
	}
}

/// The `how` name (`req.how` of `tern.route.open`) of `how`.
pub(super) const fn how_name(how: Where) -> &'static str {
	match how {
		Where::Default => "default",
		Where::Preview => "preview",
		Where::Beside => "beside",
		Where::Below => "below",
		Where::Pip => "pip",
		Where::Split(..) => "split",
		Where::Tab => "tab",
		Where::Replace(_) => "replace",
		Where::Over(_) => "over",
		Where::Glimpse => "glimpse",
	}
}

/// Opens `open.file` per `open.how`; returns the block showing it (`None`
/// when its host is not attached, or it is a directory, which the file
/// tree shows instead).
pub fn open(app: &mut Tern, mut open: Open) -> Option<u64> {
	open.file.path = resolve(app, &open.file);
	open_resolved(app, open, false)
}

/// An open of this machine's file asked for while its daemon could still
/// replace the launch's tabs ([`open_held`]).
#[cfg(native)]
pub struct Held {
	pub(super) open: Open,
	/// An HTML file opens as a page ([`open_resolved`]).
	pages:           bool,
}

/// Opens what [`open_resolved`] held back, once this machine's daemon
/// settled: among the tabs it kept, not in the launch's fresh one its
/// welcome replaced.
#[cfg(native)]
pub fn open_held(app: &mut Tern) {
	if app.daemon_ux.files.is_empty() || !app.session.local_settled() {
		return;
	}
	for Held { open, pages } in std::mem::take(&mut app.daemon_ux.files) {
		open_resolved(app, open, pages);
	}
}

/// [`open`] of a file already identified ([`resolve`], [`look_up`]), the
/// plugins not asked; with `pages` an HTML file opens as a page where this
/// build shows them ([`SHOWS_PAGES`](crate::session::SHOWS_PAGES)).
pub(in crate::view) fn open_resolved(app: &mut Tern, mut open: Open, pages: bool) -> Option<u64> {
	// Every way of opening ends here: the system's (`--open-file`, Finder)
	// come before the first frame.
	#[cfg(native)]
	if open.file.host == crate::session::hosts::LOCAL && app.session.opening_daemon() {
		app.daemon_ux.files.push(Held { open, pages });
		return None;
	}
	let _span = tracing::debug_span!("file_open", path = %open.file.path.display()).entered();
	// On the phone a file opens as a page over where it was asked for.
	open.how = phone::how(app, open.how);
	let page = pages
		&& crate::session::SHOWS_PAGES
		&& open.line.is_none()
		&& matches!(T::from_path(&open.file.path), Some(T::Html | T::Xhtml));
	let glimpse = app.session.glimpse().map(|g| g.pane);
	let looked = glimpse.filter(|&id| shown_file(app, id).as_ref() == Some(&open.file));
	// Opened to stay, the page the glimpse shows is kept there; for another
	// look it stays as it is.
	if page && let Some(id) = looked.filter(|&id| app.session.page_file(id).is_some()) {
		if !matches!(open.how, Where::Glimpse | Where::Preview) {
			app.session.keep_glimpse(open.how);
			app.files.note_recent(&open.file);
		}
		app.render();
		return Some(id);
	}
	if matches!(open.how, Where::Default | Where::Preview | Where::Replace(_))
		&& open.line.is_none()
		&& !(page && looked.is_some())
	{
		// A block already showing this file should keep its notebook kernel,
		// database connection, disassembler state, or website store.
		let path = &open.file.path;
		let url = page.then(|| paths::page_url(&open.file)).flatten();
		let existing = app
			.session
			.tabs
			.iter()
			.flat_map(crate::session::Tab::blocks)
			.find(|&id| {
				crate::session::hosts::host_of(id) == open.file.host
					&& app.session.pane(id).is_some_and(|p| {
						p.notebook().is_some_and(|b| b.path == *path)
							|| p.sqlite().is_some_and(|b| {
								b.target.path() == Some(path) || b.project_file.as_ref() == Some(path)
							})
							|| p.disasm().is_some_and(|b| b.path == *path)
							|| url
								.as_ref()
								.is_some_and(|url| p.page().is_some_and(|p| p.url == *url))
					})
			});
		if let Some(id) = existing {
			app.session.focus(id);
			if let Some(url) = url.filter(|_| app.session.pane(id).and_then(Pane::page).is_some()) {
				crate::view::browser::load(app, id, &url);
			}
			app.render();
			return Some(id);
		}
	}
	// Record departure location in global jump history before opening/switching
	// files.
	nav::record_current(app);
	let origin = crate::view::profiler::origin(app);
	let opened = app.session.open_file(&open)?;
	if !open.file.is_note() && (opened.fresh || app.files.routes.contains_key(&opened.id)) {
		let epoch = app.session.pane(opened.id)?.file()?.epoch;
		let reading = app
			.files
			.routes
			.get(&opened.id)
			.is_some_and(|r| r.epoch == epoch && r.reading);
		let route = Route {
			epoch,
			page,
			how: open.how,
			at_line: open.line.is_some(),
			origin,
			reading,
			doc: None,
		};
		// A hover or another block may already hold the file. Reuse its
		// bounded prefix rather than starting a second network request.
		let held = app.files.doc_of(&open.file);
		let doc = held.filter(|d| d.load == Load::Ready);
		if held.is_some_and(|d| app.files.unsaved(d)) {
			app.files.routes.remove(&opened.id);
		} else if doc.is_some_and(|d| d.new_file) {
			app.files.routes.remove(&opened.id);
			bind_target(app, opened.id, open.file.clone(), route, None);
		} else if let Some(text) = doc.and_then(|d| d.text.clone()) {
			app.files.routes.remove(&opened.id);
			let text = text.borrow();
			let n = text
				.text
				.floor_char(text.text.len().min(stencil_filetype::HEAD_BYTES));
			let head = text.text.text(0..n);
			bind_target(app, opened.id, open.file.clone(), route, Some(head.as_bytes()));
		} else if let Some(bytes) = held.and_then(|d| {
			d.head.clone().or_else(|| {
				if d.load == Load::Ready {
					return d.bytes.clone();
				}
				// A whole-file read continues in the hub from the inspected
				// prefix. Share that prefix on demand while the body arrives.
				app.files.fetches.iter().find_map(|f| {
					(matches!(f.what, Fetching::Read(ReadOwner::Document(id), _) if id == d.id))
						.then(|| f.bytes.get(..stencil_filetype::HEAD_BYTES))
						.flatten()
						.map(Arc::from)
				})
			})
		}) {
			app.files.routes.remove(&opened.id);
			let head = &bytes[..bytes.len().min(stencil_filetype::HEAD_BYTES)];
			bind_target(app, opened.id, open.file.clone(), route, Some(head));
		} else {
			app.files.routes.insert(opened.id, route);
		}
	}
	tracing::debug!(id = opened.id, path = %open.file.path.display(), "file block opened");
	if let Where::Over(under) = open.how {
		phone::cover(app, under);
	}
	// Other structured data defaults to its outline on the phone only.
	// JSON Lines already chose Outline (or Source for a line link).
	if opened.fresh
		&& app.session.settings.files.structured
		&& crate::view::phone::on(app)
		&& !stencil_db::format::JSONL.names(&open.file.path)
		&& app
			.session
			.pane(opened.id)
			.and_then(Pane::file)
			.map(|b| b.kind)
			== Some(Kind::Data)
	{
		let mode = open
			.line
			.map_or(Mode::Outline, |line| line_mode(Kind::Data, &open.file.path, Mode::Outline, line));
		app.session.set_file_mode(opened.id, mode);
	}
	app.files.note_recent(&open.file);
	app.render();
	if let Some(line) = open.line {
		goto(app, opened.id, line, open.col);
	}
	Some(opened.id)
}

/// The file block `id` shows: its text, or an HTML file's page.
fn shown_file(app: &Tern, id: u64) -> Option<FileRef> {
	let block = app.session.pane(id)?.file();
	block.map_or_else(|| app.session.page_file(id), |b| Some(b.file.clone()))
}

/// The file the glimpse shows, as its text or its page.
pub(in crate::view) fn glimpsed(app: &Tern) -> Option<FileRef> {
	shown_file(app, app.session.glimpse()?.pane)
}

/// Whether `doc`'s blocks offer its page (Rendered): an HTML file, by its
/// content too (an `.html` may hold an SVG drawing), where this build shows
/// pages.
pub(super) fn has_page(doc: &Doc) -> bool {
	let html = |ty| matches!(ty, Some(T::Html | T::Xhtml));
	crate::session::SHOWS_PAGES
		&& html(T::from_path(&doc.file.path))
		&& paths::page_url(&doc.file).is_some()
		&& doc.load == Load::Ready
		&& doc.disk.is_some()
		&& doc.text.as_ref().is_some_and(|text| {
			let text = &text.borrow().text;
			let end = text.floor_char(text.len().min(stencil_filetype::HEAD_BYTES));
			html(T::detect(&doc.file.path, None, text.text(0..end).as_bytes()))
		})
}

/// The block ⌘E acts on: the glimpse while the keys are in the Files pane it
/// opened from, else the focused block.
pub(in crate::view) fn source_target(app: &Tern) -> Option<u64> {
	app.session
		.glimpse()
		.map(|g| g.pane)
		.filter(|&id| crate::view::files::has_focus(app) && shown_file(app, id).is_some())
		.or_else(|| app.session.focus_id())
}

/// Whether block `id` switches between an HTML file's page and its source
/// (⌘E).
pub(in crate::view) fn toggles_page(app: &Tern, id: u64) -> bool {
	app.session.page_file(id).is_some() || app.files.doc_of_block(id).is_some_and(has_page)
}

/// Rendered: the page of HTML file block `id`'s file, in the text's place.
///
/// The page shows the file as saved, so a block with unsaved text keeps it
/// (a glimpse by staying as a block) and the page opens beside it.
pub(super) fn show_page(app: &mut Tern, id: u64) {
	let Some((file, epoch, dirty)) = app
		.session
		.pane(id)
		.and_then(Pane::file)
		.map(|b| (b.file.clone(), b.epoch, b.dirty))
	else {
		return;
	};
	let Some(url) = paths::page_url(&file) else {
		return;
	};
	let Some(doc) = app.files.doc_of_block(id).filter(|d| has_page(d)) else {
		return;
	};
	if !dirty && !app.files.unsaved(doc) {
		let route = Route {
			epoch,
			page: true,
			how: Where::Default,
			at_line: false,
			origin: None,
			reading: false,
			doc: None,
		};
		let look = app
			.session
			.pane(id)
			.and_then(Pane::file)
			.and_then(|b| b.page.clone());
		// Its name decides from here: `has_page` read the content.
		bind_target(app, id, file, route, Some(&[]));
		if let Some(((profile, zoom), page)) =
			look.zip(app.session.pane_mut(id).and_then(Pane::page_mut))
		{
			(page.profile, page.zoom) = (profile, zoom);
		}
		app.render();
		return;
	}
	if let Some(handle) = file_handle(app, id) {
		handle.with_view(&mut app.ui, |ui, view| view.reset_mode_control(ui));
	}
	if app.session.is_glimpse(id) {
		app.session.keep_glimpse(Where::Beside);
	}
	let open = app.session.tab().and_then(|tab| {
		tab.blocks()
			.into_iter()
			.find(|&block| app.session.page_file(block).as_ref() == Some(&file))
	});
	if let Some(page) = open {
		app.session.focus(page);
		crate::view::browser::load(app, page, &url);
	} else {
		let profile = app.session.new_page_profile(&file.dir(), file.host);
		app.session.new_browser_beside(id, &url, profile);
	}
	app.render();
}

/// Source: the text of the HTML file whose page browser block `id` shows, in
/// the page's place once it is looked up ([`look_up`]); beside it while the
/// block has other tabs, which would go with the page.
pub(in crate::view) fn show_source(app: &mut Tern, id: u64) {
	let Some(page) = app.session.page_file(id) else {
		return;
	};
	look_up(app, page.clone(), move |app, file, kind| {
		if app.session.page_file(id).as_ref() != Some(&page) {
			// It went to another page, or closed, meanwhile.
			return;
		}
		if kind == crate::pathlink::Kind::Missing {
			// Its text would open as a new, empty file.
			stencil_kit::toast_level(
				&mut app.ui,
				stencil_kit::ToastLevel::Info,
				file.name(),
				&stencil_i18n::tr!("files_carly.carly_attach.not_found"),
			);
			return;
		}
		let tabs = app.session.pane(id).and_then(Pane::tabs);
		if tabs.is_some_and(|tabs| tabs.len() > 1) {
			app.session.focus(id);
			open_source(app, Open::new(file, Where::Beside));
			return;
		}
		app.files.note_recent(&file);
		app.session.show_page_source(id, file);
		bind::choose_mode(app, id, false);
		app.render();
	});
}

/// Per-open policy, never applied to a restored editor or explicit source.
#[derive(Clone, Copy)]
pub(super) struct Route {
	epoch:          u64,
	page:           bool,
	how:            Where,
	at_line:        bool,
	origin:         Option<u64>,
	reading:        bool,
	/// The document asked for unsaved text before a page shows
	/// ([`page_settled`]).
	pub(super) doc: Option<u64>,
}

/// Inspect the file through its owning hub before attaching a document,
/// starting a database connection, or loading an active browser page. Keep
/// the promised block id even if the request completes on a later frame.
pub(super) fn inspect_routes(app: &mut Tern) {
	if app.files.routes.is_empty() {
		return;
	}
	let files = &mut app.files;
	files.routes.retain(|id, r| {
		app.session
			.pane(*id)
			.and_then(Pane::file)
			.is_some_and(|b| b.epoch == r.epoch && !b.dirty)
	});
	let requests: Vec<_> = files
		.routes
		.iter()
		.filter_map(|(&id, r)| {
			let b = app.session.pane(id)?.file()?;
			(!r.reading && files.is_linked(b.file.host)).then(|| (id, *r, b.file.clone()))
		})
		.collect();
	for (id, Route { epoch, page, .. }, file) in requests {
		// A page's address takes the path the host's hub makes of its `~`.
		let rooted = crate::session::hosts::on_this_machine(file.host) || !file.path.starts_with("~");
		if page && rooted && !page_settled(app, id, &file) {
			continue;
		}
		app.files
			.routes
			.get_mut(&id)
			.expect("pending route")
			.reading = true;
		if page && !rooted {
			let host = file.host;
			fetch::locate(app, &file, move |app, path| {
				let Some(route) = app.files.routes.get_mut(&id).filter(|r| r.epoch == epoch) else {
					return;
				};
				route.reading = false;
				route.page = path.is_some();
				if let Some(path) = path {
					app.session.move_file(id, &FileRef { host, path });
				}
				app.render();
			});
			continue;
		}
		read_through(
			app,
			ReadOwner::Viewer(id),
			&file,
			Vec::new(),
			stencil_filetype::HEAD_BYTES as u64,
			move |app, read| {
				let Some(r) = app
					.files
					.routes
					.get(&id)
					.copied()
					.filter(|r| r.epoch == epoch)
				else {
					return;
				};
				app.files.routes.remove(&id);
				let Some(block) = app
					.session
					.pane(id)
					.and_then(Pane::file)
					.filter(|b| b.epoch == epoch && !b.dirty)
				else {
					return;
				};
				let file = block.file.clone();
				let head = match read.as_ref() {
					Ok((bytes, _)) => Some(bytes.as_slice()),
					Err(wire::Error::NotFound) => None,
					Err(_) => return, // the normal file load will show the host's error
				};
				bind_target(app, id, file, r, head);
			},
		);
	}
}

/// Whether block `id`'s route may show `file`'s page: its hub said it holds no
/// unsaved text of it. Text it does hold (kept over a restart, or typed in
/// another window) shows in the editor, the route over; until the hub answers,
/// the route waits.
fn page_settled(app: &mut Tern, id: u64, file: &FileRef) -> bool {
	let files = &mut app.files;
	let held = files.doc_of(file).map(|d| (d.id, d.answered()));
	let (doc, answered) = held.unwrap_or_else(|| {
		let doc = files.client.open(file, true);
		files.push_doc(Doc::new(doc, file.clone(), Kind::guess(&file.path)));
		(doc, false)
	});
	if let Some(route) = files.routes.get_mut(&id) {
		route.doc = Some(doc);
	}
	if !answered {
		return false;
	}
	let unsaved = files.doc(doc).is_some_and(|d| files.unsaved(d));
	if unsaved {
		files.routes.remove(&id);
	}
	!unsaved
}

fn bind_target(app: &mut Tern, id: u64, file: FileRef, route: Route, head: Option<&[u8]>) {
	use crate::session::{
		Body,
		disasm::DisasmBlock,
		notebook::NotebookBlock,
		place::{TargetKind, target_for_head},
		profiler::ProfileBlock,
		sqlite::{SqliteBlock, Start, Startup, Target},
	};
	let ty = T::detect(&file.path, None, head.unwrap_or_default());
	let kind = target_for_head(&file.path, ty, head, route.at_line, &app.session.settings.sqlite);
	let page = route.page && head.is_some() && matches!(ty, Some(T::Html | T::Xhtml));
	let url = page.then(|| paths::page_url(&file)).flatten();
	let dir = file.dir();
	let path = file.path;
	let body = if let Some(url) = url {
		use stencil_kit::browser::{Page, Tabs};
		// A look runs the page's scripts away from the user's sign-ins, until
		// it is kept.
		let profile = if app.session.is_glimpse(id) {
			stencil_webview::WebProfile::Private
		} else {
			app.session.new_page_profile(&dir, file.host)
		};
		Body::Browser(Tabs::new(Page { profile, ..Page::new(url) }))
	} else if !route.at_line
		&& route.how != Where::Glimpse
		&& file.host == crate::session::hosts::LOCAL
		&& app.session.settings.disasm.open_executables
		&& head.is_some_and(|bytes| {
			let owner = stencil_disasm::BackendId::database_owner(&path);
			let compatible = owner.is_none() || ty == T::from_path(&path);
			compatible && stencil_disasm::is_supported_binary(&path, bytes)
		}) {
		Body::Disasm(Box::new(DisasmBlock::new(path, None, &app.session.settings.disasm)))
	} else {
		match kind {
			TargetKind::File => return,
			TargetKind::Profile => {
				crate::view::profiler::remember(app, route.origin, id);
				Body::Profile(Box::new(ProfileBlock::recorded(path)))
			},
			TargetKind::Notebook => Body::Notebook(Box::new(NotebookBlock::new(path))),
			TargetKind::Sqlite | TargetKind::TextTable | TargetKind::Project => {
				if kind == TargetKind::TextTable && crate::view::phone::on(app) {
					record::show_table_mode(app, id);
					return;
				}
				let project = (kind == TargetKind::Project).then(|| path.clone());
				let mut b = SqliteBlock::new(Target::File { path, read_only: false }, Start::Open);
				if project.is_some() {
					b.project_file = project;
					b.startup = Some(Startup { project: true, ..Startup::default() });
				}
				Body::Sqlite(Box::new(b))
			},
		}
	};
	app.session.bind_file_body(id, body);
}

/// Opens a file's source directly, bypassing specialized viewers.
pub(in crate::view) fn open_source(app: &mut Tern, open: Open) -> Option<u64> {
	let opened = app.session.open_file(&open)?;
	app.files.routes.remove(&opened.id);
	bind::choose_mode(app, opened.id, false);
	app.session.set_file_mode(opened.id, Mode::Source);
	if let Some(under) = app.session.covered(opened.id) {
		phone::cover(app, under);
	}
	app.files.note_recent(&open.file);
	app.render();
	Some(opened.id)
}

/// What Tern opens for the system: files in file blocks, folders in a tab.
///
/// An alternate handler ("Open With"), never the default, for text, source
/// code, Markdown, images and SVG; folders get "Open in Tern"
/// ([`open_files`]); file managers start the terminal emulator in a folder
/// (`crate::view::world::BUNDLE`'s desktop entry,
/// `crate::view::world::boot`'s launch directory). The `tern:`
/// scheme carries "Connect from mobile" codes (`tern://pair?…`,
/// [`crate::view::pair`]), links to omp sessions (`tern://omp?…`,
/// `crate::view::session_link`), to panes and tabs (`tern://pane/…`,
/// `tern://tab/…`, [`crate::view::jump`]) and to a host's window
/// (`tern://attach?…`, `tern remote attach`).
pub fn associations() -> stencil_window::Associations {
	use stencil_window::{FileRole, FileType, UrlScheme};
	/// The OS's owned description for one kind of file.
	fn kind(
		name: impl Into<String>,
		role: FileRole,
		extensions: &[&str],
		mime: &[&str],
	) -> FileType {
		association(name, role, extensions.iter().copied(), mime.iter().copied())
	}
	fn association<'a>(
		name: impl Into<String>,
		role: FileRole,
		extensions: impl Iterator<Item = &'a str>,
		mime: impl Iterator<Item = &'a str>,
	) -> FileType {
		FileType {
			name: name.into(),
			extensions: extensions.map(str::to_owned).collect(),
			mime_types: mime.map(str::to_owned).collect(),
			role,
			uti: None,
			icon: None,
		}
	}
	// Register all aliases only for explicitly selected formats. Some groups
	// below deliberately claim a narrower set of extensions or MIME types.
	fn suffixes(types: &[T]) -> impl Iterator<Item = &'static str> + '_ {
		types.iter().flat_map(|ty| ty.extensions().iter().copied())
	}
	fn registered(name: impl Into<String>, role: FileRole, types: &[T]) -> FileType {
		association(
			name,
			role,
			suffixes(types),
			types.iter().flat_map(|ty| ty.mimes().iter().copied()),
		)
	}
	stencil_window::Associations {
		schemes:    vec![UrlScheme {
			scheme: String::from("tern"),
			name:   stencil_i18n::tr!("files_carly.file_opening.tern_link").into_owned(),
		}],
		file_types: vec![
			association(
				stencil_i18n::tr!("files_carly.file_opening.plain_text"),
				FileRole::Editor,
				suffixes(&[T::PlainText, T::Log]),
				T::PlainText.mimes().iter().copied(),
			),
			kind(
				stencil_i18n::tr!("files_carly.file_opening.markdown"),
				FileRole::Editor,
				&["md", "markdown", "mdown", "mkd"],
				T::Markdown.mimes(),
			),
			kind(
				stencil_i18n::tr!("files_carly.file_opening.source_code"),
				FileRole::Editor,
				&[
					"rs", "js", "mjs", "ts", "tsx", "jsx", "py", "rb", "go", "c", "h", "cc", "cpp",
					"hpp", "swift", "kt", "java", "sh", "zsh", "fish", "css", "html", "xml", "sql",
					"lua", "zig", "nix",
				],
				&[stencil_filetype::mime::TEXT_X_SOURCE],
			),
			kind(
				stencil_code::Kind::Data.label(),
				FileRole::Editor,
				&[
					"json",
					"jsonc",
					"json5",
					"jsonl",
					"ndjson",
					"toml",
					"yaml",
					"yml",
					"ini",
					"cfg",
					"properties",
					"env",
				],
				&[
					stencil_filetype::mime::APPLICATION_JSON,
					stencil_filetype::mime::APPLICATION_JSONC,
					stencil_filetype::mime::APPLICATION_JSON5,
					stencil_filetype::mime::APPLICATION_JSONL,
					stencil_filetype::mime::APPLICATION_X_NDJSON,
					stencil_filetype::mime::APPLICATION_TOML,
					stencil_filetype::mime::APPLICATION_YAML,
					stencil_filetype::mime::APPLICATION_X_YAML,
					stencil_filetype::mime::TEXT_YAML,
					stencil_filetype::mime::TEXT_X_INI,
					stencil_filetype::mime::TEXT_X_JAVA_PROPERTIES,
				],
			),
			registered(stencil_code::Kind::Tasks.label(), FileRole::Editor, &[T::Justfile]),
			registered(stencil_code::Kind::BinaryData.label(), FileRole::Viewer, &[
				T::Bson,
				T::MsgPack,
				T::Cbor,
			]),
			association(
				stencil_i18n::tr!("files_carly.file_opening.image"),
				FileRole::Viewer,
				stencil_image::Format::all_extensions().chain(T::Svgz.extensions().iter().copied()),
				stencil_image::Format::ALL
					.iter()
					.map(|f| f.file_type().mime()),
			),
			registered(
				stencil_i18n::tr!("files_carly.file_opening.svg_drawing"),
				FileRole::Editor,
				&[T::Svg],
			),
			registered(stencil_code::Kind::Diagram.label(), FileRole::Editor, &[
				T::Mermaid,
				T::Graphviz,
			]),
			association(
				stencil_code::Kind::Pdf.label(),
				FileRole::Viewer,
				suffixes(&[T::Pdf, T::Illustrator]),
				T::Pdf.mimes().iter().copied(),
			),
			{
				let audio =
					[T::Mp3, T::M4a, T::Wav, T::Aac, T::Flac, T::Ogg, T::Opus, T::Aiff, T::Caf, T::Wma];
				association(
					stencil_code::Kind::Audio.label(),
					FileRole::Viewer,
					suffixes(&audio),
					audio.into_iter().filter(|ty| *ty != T::Caf).map(T::mime),
				)
			},
			registered(stencil_code::Kind::Video.label(), FileRole::Viewer, &[
				T::Mp4,
				T::Mov,
				T::Webm,
				T::Mkv,
				T::Avi,
			]),
			registered(stencil_code::Kind::Slides.label(), FileRole::Viewer, &[T::Pptx]),
			{
				let fonts = [T::Ttf, T::Otf, T::Ttc, T::Otc, T::Woff, T::Woff2];
				// OTC and TTC share a MIME type.
				association(
					stencil_code::Kind::Font.label(),
					FileRole::Viewer,
					suffixes(&fonts),
					fonts.into_iter().filter(|ty| *ty != T::Otc).map(T::mime),
				)
			},
			registered(stencil_code::Kind::Document.label(), FileRole::Viewer, &[T::Rtf]),
			registered(stencil_code::Kind::Document.label(), FileRole::Viewer, &[T::Odt]),
			registered(stencil_code::Kind::Document.label(), FileRole::Viewer, &[T::Epub]),
			registered("Email", FileRole::Viewer, &[T::Eml, T::Mbox]),
			registered("Calendar", FileRole::Viewer, &[T::Calendar]),
			kind("Contact", FileRole::Viewer, T::Vcard.extensions(), &[T::Vcard.mime()]),
			kind(
				"Certificate or Key",
				FileRole::Viewer,
				&["pem", "crt", "cer", "der", "csr", "p12", "pfx", "pub", "gpg", "pgp", "rsa"],
				&[
					stencil_filetype::mime::APPLICATION_X_PEM_FILE,
					stencil_filetype::mime::APPLICATION_PKIX_CERT,
					stencil_filetype::mime::APPLICATION_PKCS10,
					stencil_filetype::mime::APPLICATION_X_PKCS12,
					stencil_filetype::mime::APPLICATION_PGP_KEYS,
					stencil_filetype::mime::APPLICATION_PGP_ENCRYPTED,
				],
			),
			registered("Property List", FileRole::Editor, &[T::Plist]),
			registered("Provisioning Profile", FileRole::Viewer, &[T::MobileProvision]),
			registered("BitTorrent", FileRole::Viewer, &[T::Torrent]),
			kind("MIDI Audio", FileRole::Viewer, T::Midi.extensions(), &[T::Midi.mime()]),
			registered("Windows Shortcut", FileRole::Viewer, &[T::Lnk]),
			kind(
				"ML Model or Tensor Data",
				FileRole::Viewer,
				&["safetensors", "npy", "npz", "onnx", "gguf", "pt", "pth", "pkl", "pickle"],
				&[stencil_filetype::mime::APPLICATION_OCTET_STREAM],
			),
			kind(
				stencil_code::Kind::Archive.label(),
				FileRole::Viewer,
				&[
					"zip", "tar", "tgz", "gz", "bz2", "xz", "zst", "7z", "rar", "iso", "pkg", "xar",
					"car", "crx", "aar", "egg", "kmz", "cab", "cpio", "rpm", "deb", "asar", "lzh",
					"arj",
				],
				&[
					stencil_filetype::mime::APPLICATION_ZIP,
					stencil_filetype::mime::APPLICATION_X_TAR,
					stencil_filetype::mime::APPLICATION_GZIP,
					stencil_filetype::mime::APPLICATION_X_7Z_COMPRESSED,
					stencil_filetype::mime::APPLICATION_X_XAR,
				],
			),
			kind(
				stencil_code::Kind::Markup.label(),
				FileRole::Editor,
				&["org", "rst", "rest", "mediawiki", "wiki"],
				&[
					stencil_filetype::mime::TEXT_ORG,
					stencil_filetype::mime::TEXT_X_ORG,
					stencil_filetype::mime::TEXT_X_RST,
				],
			),
			registered(stencil_code::Kind::Markup.label(), FileRole::Editor, &[T::AsciiDoc]),
			registered(stencil_code::Kind::Markup.label(), FileRole::Editor, &[T::Man]),
			registered(stencil_code::Kind::Model.label(), FileRole::Viewer, &[T::Collada]),
			registered(stencil_code::Kind::Model.label(), FileRole::Viewer, &[T::ThreeMf, T::Amf]),
			kind(
				stencil_code::Kind::Model.label(),
				FileRole::Viewer,
				&["x3d", "x3dz", "off", "xyz", "pts", "pcd", "las"],
				&[stencil_filetype::mime::MODEL_X3D_XML],
			),
			registered(
				stencil_i18n::tr!("files_carly.file_opening.sqlite_project"),
				FileRole::Editor,
				&[T::Sqbpro],
			),
			registered(
				stencil_i18n::tr!("files_carly.file_opening.jupyter_notebook"),
				FileRole::Editor,
				&[T::Ipynb],
			),
			association(
				stencil_i18n::tr!("files_carly.file_opening.cpu_profile"),
				FileRole::Viewer,
				suffixes(&[T::CpuProfile, T::Pprof, T::FoldedProfile, T::PerfProfile]),
				std::iter::empty(),
			),
		]
		.into_iter()
		// JSON and JSON Lines already have a structured-data association;
		// the fact SQLite can also show them as a table is not another type.
		.chain(stencil_db::format::FORMATS.iter().filter_map(|f| {
			if f.types() == stencil_db::format::JSONL.types()
				|| f.types() == stencil_db::format::JSON_ARRAY.types()
			{
				return None;
			}
			let role = if f.table().is_some() {
				FileRole::Viewer
			} else {
				FileRole::Editor
			};
			Some(association(f.name(), role, f.extensions(), f.mimes()))
		}))
		.collect(),
		folders:    true,
	}
}

/// The system asked to open `paths`: each file in a tab of its own, in its
/// directory, or revealed where already open; a directory in a tab there.
///
/// Finder's "Open With", the Dock icon, `--open-file` and second launches
/// ask. A directory a window launched for takes its fresh tab
/// ([`Session::launch_in`](crate::session::Session::launch_in)).
pub fn open_files(app: &mut Tern, paths: &[PathBuf]) {
	for path in paths {
		#[cfg(native)]
		if path.is_dir() {
			app.session.launch_in(path.clone(), None);
			continue;
		}
		open_from(app, Open::new(FileRef::local(path.clone()), Where::Tab), plugins::Origin::System);
	}
	app.render();
}

/// A file the tree renamed or moved (or a directory holding open files):
/// blocks showing it follow to `to`, keeping their text, dirty state and
/// view. Its host's hub is told whether or not this window shows it: other
/// windows, and unsaved text no window shows, follow there
/// ([`client::Files::moved`]).
pub fn moved(app: &mut Tern, from: &FileRef, to: &FileRef) {
	app.files.client.moved(from, to);
	let pages = app.session.pages_moved(from, to);
	if follow(app, from, to) || pages {
		app.render();
	}
}

/// Document `doc`'s hub has its buffer at `to` now: renamed or saved there by
/// any window. The blocks showing it follow, if this window did not move
/// them itself; whether anything changed.
pub(super) fn doc_moved(app: &mut Tern, doc: u64, to: &str) -> bool {
	let Some(d) = app.files.doc_mut(doc) else {
		return false;
	};
	let gone = matches!(d.bar, Bar::Deleted { .. });
	if gone {
		// It was not deleted, it is here.
		d.bar = Bar::None;
	}
	if crate::files::client::same_path(&d.file.path.to_string_lossy(), to) {
		return gone;
	}
	let from = d.file.clone();
	d.file.path = PathBuf::from(to);
	let file = d.file.clone();
	if matches!(T::from_path(&from.path), Some(T::Html | T::Xhtml)) {
		let to = file.clone();
		fetch::stat(app, &from.clone(), move |app, found| {
			// Saved as another file, the one its pages show is still there.
			if found == Err(wire::Error::NotFound) && app.session.pages_moved(&from, &to) {
				app.render();
			}
		});
	}
	let shown: Vec<u64> = app
		.files
		.blocks
		.iter()
		.filter(|s| s.doc == doc)
		.map(|s| s.id)
		.collect();
	for id in shown {
		let epoch = app.session.move_file(id, &file);
		if let (Some(epoch), Some(shown)) = (epoch, app.files.block_mut(id)) {
			shown.epoch = epoch;
		}
	}
	true
}

/// Has the blocks showing `from`, or a file below it, show `to`, without the
/// render or a word to the hub (Save As tells it itself): whether any did.
pub(super) fn follow(app: &mut Tern, from: &FileRef, to: &FileRef) -> bool {
	app.files.jumps.follow_rename(from, to);
	let moved = app.session.file_moved(from, to);
	if moved.is_empty() {
		return false;
	}
	for doc in &mut app.files.docs {
		if doc.file.host != from.host {
			continue;
		}
		if doc.file.path == from.path {
			doc.file = to.clone();
		} else if let Ok(rest) = doc.file.path.strip_prefix(&from.path) {
			doc.file = FileRef { host: to.host, path: to.path.join(rest) };
		}
	}
	// Rebinding keeps the text: it is the same buffer at its hub.
	for id in moved {
		if let Some(shown) = app.files.block_mut(id)
			&& let Some(block) = app.session.pane(id).and_then(Pane::file)
		{
			shown.epoch = block.epoch;
		}
	}
	true
}

/// Document `doc`'s hub knows it as `path` now: when it was a note, Save As
/// made it that file, and its blocks follow.
pub(super) fn note_became_file(app: &mut Tern, doc: u64, path: &str) {
	let Some(note) = app
		.files
		.doc(doc)
		.map(|d| d.file.clone())
		.filter(FileRef::is_note)
	else {
		return;
	};
	if wire::note_id(path).is_none() {
		if let Some(d) = app.files.doc_mut(doc) {
			d.save_as = SaveAs::Idle;
		}
		let file = FileRef { host: note.host, path: PathBuf::from(path) };
		follow(app, &note, &file);
	}
}

/// A file the tree trashed (or a directory holding open files): clean
/// blocks show the deleted bar with Close, dirty ones keep their text as
/// unsaved work at the old path (Save recreates it).
pub fn removed(app: &mut Tern, file: &FileRef) {
	let mut any = false;
	for doc in &mut app.files.docs {
		let inside = doc.file.host == file.host
			&& (doc.file.path == file.path || doc.file.path.starts_with(&file.path));
		if inside {
			doc.disk = None;
			doc.bar = Bar::Deleted { dirty: app.files.client.dirty(doc.id) };
			any = true;
		}
	}
	if any {
		app.render();
	}
}

/// Moves file block `id`'s caret to `line`, `col` (1-based) and shows it, or
/// selects the lines of a range.
pub fn goto(app: &mut Tern, id: u64, line: LineRange, col: Option<u32>) {
	nav::record_current(app);
	let moved = {
		let Tern { ui, stage, files, session, .. } = app;
		let Some(handle) = stage.registered::<stencil_editor::FileHandle>(id).copied() else {
			return;
		};
		// A text still loading may not hold the line yet: the target waits
		// for the whole text (sync applies it).
		let doc = session
			.pane(id)
			.and_then(Pane::file)
			.and_then(|b| files.doc_of(&b.file))
			.filter(|d| d.load == Load::Ready)
			.and_then(|d| d.text.clone());
		match doc {
			Some(doc) => {
				handle.with_view(ui, |ui, view| view.goto(ui, &doc.borrow(), line, col));
				true
			},
			None => {
				if let Some(block) = session.pane_mut(id).and_then(Pane::file_mut) {
					block.goto = Some((line, col));
				}
				false
			},
		}
	};
	if moved {
		super::code_host::selection_changed(app, id);
	}
}
