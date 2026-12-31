//! Tests of file blocks: opening, loading, editing, saving and closing through
//! a real file hub.

use std::{
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
	thread,
	time::{Duration, Instant},
};

use stencil_code::{CodeAction, CodeView};
#[cfg(all(desktop, unix))]
use stencil_math::Vec2;
#[cfg(all(desktop, unix))]
use stencil_platform::{Event, ScrollPhase, SwipeDirection};
#[cfg(all(desktop, unix))]
use stencil_ui::{Key, Modifiers, Pointer, PointerButton};

use super::{
	paths::{file_url_text, fold_posix, linked_path, page_url},
	predict::{DEBOUNCE_MS, PredictError, PredictProvider, PredictRequest},
	*,
};
use crate::{
	daemon::client::Update,
	session::{Session, hosts::LOCAL},
	settings::Settings,
};

#[cfg(desktop)]
#[test]
fn dropping_a_path_query_cancels_its_outstanding_rpc() {
	let dir = tempfile::tempdir().unwrap();
	let root = dir.path();
	std::fs::write(root.join("Cargo.toml"), "").unwrap();
	let file = root.join("query.rs");
	std::fs::write(&file, "fn main() {}").unwrap();
	let hub = hub();
	let mut app = Tern::new(Session::new(Settings::default(), root.to_owned(), true));
	app.files.client.in_process(LOCAL, &hub);
	app.files
		.client
		.set_lsp_config(crate::files::tests::mock_lsp());
	let query = app.files.lsp_query(
		file.display().to_string(),
		"hover",
		serde_json::json!({"line":1,"col":1}),
	);
	let wait_for = |app: &mut Tern, marker: &str| {
		let deadline = Instant::now() + Duration::from_secs(5);
		while !root.join(marker).exists() {
			assert!(Instant::now() < deadline, "no {marker}");
			poll(app);
			thread::sleep(Duration::from_millis(2));
		}
	};
	wait_for(&mut app, "hovering");
	drop(query);
	wait_for(&mut app, "canceled");
}

#[test]
fn go_to_definition_lists_uses_only_at_the_definition() {
	use stencil_ui::{Key, KeyPress, Modifiers};

	use crate::view::commands::Command;

	let dir = tempfile::tempdir().unwrap();
	let hub = hub();
	let (mut app, block) = window_on_source(&hub, dir.path(), "symbol example.rs");

	let definition = TWICE.find("twice").unwrap();
	let recursive = TWICE.find("    twice").unwrap() + 4;
	let unused = TWICE.find("unused").unwrap();
	let head = |app: &Tern| code_head(app, block);
	let set_head = |app: &mut Tern, at| set_code_head(app, block, at);
	let click = |app: &mut Tern, byte| {
		let mods = Modifiers { primary: true, ..Modifiers::default() };
		assert!(lsp::on_cmd_click(app, block, byte, mods, None));
	};
	let list = |app: &Tern| app.ui.get_element_by_id("tn-lsp-list");
	let pick_first = |app: &mut Tern| {
		assert!(lsp::on_key(app, block, &KeyPress::new(Key::Enter, Modifiers::default())));
		assert!(list(app).is_none());
	};
	let check_uses = |app: &mut Tern| {
		until(app, "references", |app| list(app).is_some());
		pick_first(app);
		assert_eq!(head(app), recursive, "the first reference is the recursive call");
	};

	click(&mut app, recursive + 1);
	until(&mut app, "jump to declaration from the function body", |app| head(app) == definition);
	assert!(list(&app).is_none());

	click(&mut app, definition + 1);
	check_uses(&mut app);

	set_head(&mut app, definition + 2);
	lsp::run_command(&mut app, Command::LspGoToDefinition);
	check_uses(&mut app);

	set_head(&mut app, definition + 2);
	lsp::run_command(&mut app, Command::LspFindReferences);
	until(&mut app, "explicit references", |app| list(app).is_some());
	pick_first(&mut app);
	assert_eq!(head(&app), definition, "explicit Find References still includes the declaration");

	set_head(&mut app, definition + "twice".len());
	lsp::run_command(&mut app, Command::LspGoToDefinition);
	until(&mut app, "jump from the exclusive end of the definition range", |app| {
		head(app) == definition
	});
	assert!(list(&app).is_none());

	click(&mut app, unused + 1);
	let empty = stencil_i18n::tr!("files_carly.editor.no_references");
	until(&mut app, "no references for the unused symbol", |app| {
		let ui = &app.ui;
		ui.children(ui.body()).iter().any(|&node| {
			ui.has_class(node, "toast") && ui.text_content(node).ends_with(empty.as_ref())
		})
	});
	assert!(list(&app).is_none());
	assert_eq!(head(&app), unused + 1);
}

#[test]
fn a_definitions_uses_give_way_to_what_the_user_did_since() {
	use stencil_ui::{Key, KeyPress, Modifiers};

	use crate::view::commands::Command;

	let dir = tempfile::tempdir().unwrap();
	let hub = hub();
	let (mut app, block) = window_on_source(&hub, dir.path(), "symbol example.rs");
	let definition = TWICE.find("twice").unwrap();
	let unused = TWICE.find("unused").unwrap();
	let ask = |app: &mut Tern| {
		set_code_head(app, block, definition + 2);
		lsp::run_command(app, Command::LspGoToDefinition);
		until(app, "the uses asked for", lsp::awaits_uses);
	};
	let list = |app: &Tern| app.ui.get_element_by_id("tn-lsp-list");

	ask(&mut app);
	set_code_head(&mut app, block, unused);
	until(&mut app, "the late answer", |app| !lsp::awaits_uses(app));
	assert!(list(&app).is_none(), "uses of a symbol the caret left");
	assert_eq!(code_head(&app, block), unused);

	ask(&mut app);
	lsp::run_command(&mut app, Command::LspFindReferences);
	assert!(!lsp::awaits_uses(&app), "the newer request replaces the older one");
	until(&mut app, "explicit references", |app| list(app).is_some());
	assert!(lsp::on_key(&mut app, block, &KeyPress::new(Key::Enter, Modifiers::default())));
	assert_eq!(code_head(&app, block), definition, "the list includes the declaration");
}

/// The server answers with a plain `Location` over the whole function, which
/// its recursive call is inside of too.
#[test]
fn a_use_inside_its_definitions_range_goes_to_the_definition() {
	use crate::view::commands::Command;

	let dir = tempfile::tempdir().unwrap();
	let hub = hub();
	let (mut app, block) = window_on_source(&hub, dir.path(), "enclosing.rs");
	let definition = TWICE.find("twice").unwrap();
	let recursive = TWICE.find("    twice").unwrap() + 4;
	let list = |app: &Tern| app.ui.get_element_by_id("tn-lsp-list");

	set_code_head(&mut app, block, recursive + 1);
	lsp::run_command(&mut app, Command::LspGoToDefinition);
	until(&mut app, "jump from the recursive call", |app| code_head(app, block) == definition);
	assert!(list(&app).is_none());

	set_code_head(&mut app, block, definition + 1);
	lsp::run_command(&mut app, Command::LspGoToDefinition);
	until(&mut app, "uses from the name itself", |app| list(app).is_some());
}

#[test]
fn a_renamed_files_text_knows_its_new_path() {
	let dir = tempfile::tempdir().unwrap();
	let hub = hub();
	let (mut app, block) = window_on(&hub, dir.path());
	let old = file_in(dir.path(), "old.txt", "text\n");
	open(&mut app, Open::new(old.clone(), Where::Replace(block))).expect("a block");
	until(&mut app, "loaded text", |app| text(app, block).as_deref() == Some("text\n"));
	let new = FileRef::local(old.path.with_file_name("new.txt"));
	std::fs::rename(&old.path, &new.path).unwrap();
	app.files.client.moved(&old, &new);
	until(&mut app, "the new path", |app| {
		app.files.doc_of_block(block).is_some_and(|d| {
			d.file == new
				&& d
					.text
					.as_ref()
					.is_some_and(|t| Path::new(&t.borrow().meta.path) == new.path)
		})
	});
}

#[test]
fn markdown_images_resolve_against_the_file() {
	let tmp = tempfile::tempdir().expect("a temporary folder");
	let repo = tmp.path().join("repo");
	std::fs::create_dir_all(repo.join(".git")).expect("a repository");
	std::fs::create_dir_all(repo.join("docs")).expect("a folder in it");
	std::fs::create_dir_all(repo.join("img")).expect("an image folder");
	std::fs::write(repo.join("img/a.png"), b"png").expect("an image");
	let shot = tmp.path().join("shot.png");
	std::fs::write(&shot, b"png").expect("an image outside the repository");
	let readme = FileRef { host: LOCAL, path: repo.join("docs/README.md") };
	// `/`-rooted: the repository's, as GitHub reads it, when it is there.
	assert_eq!(asset_path(&readme, "/img/a.png"), repo.join("img/a.png"));
	// Else the file system's: an absolute path written in a repository.
	assert_eq!(asset_path(&readme, &shot.to_string_lossy()), shot);
	assert_eq!(asset_path(&readme, "b.png"), repo.join("docs/b.png"));
	assert_eq!(asset_path(&readme, "./pics/my%20b.png?raw=1"), repo.join("docs/pics/my b.png"));
	assert_eq!(asset_path(&readme, "../img/a.png#gh-dark-mode-only"), repo.join("img/a.png"));
	let url = format!("file://{}", shot.to_string_lossy().replace(' ', "%20"));
	assert_eq!(asset_path(&readme, &url), shot);
	let outside = FileRef { host: LOCAL, path: tmp.path().join("notes.md") };
	assert_eq!(asset_path(&outside, "/img/a.png"), PathBuf::from("/img/a.png"));
	assert_eq!(asset_path(&outside, "~/a.png"), crate::session::home_dir().join("a.png"));
}

/// A rendered Markdown file draws its images from disk through the file
/// hub (relative, absolute, `file://`, `data:`), a wide one scaled to the
/// column keeping its ratio, and a missing one as a chip with its alt text.
#[test]
fn a_rendered_markdown_file_shows_its_images() {
	let dir = tempfile::tempdir().expect("tmp");
	let dir = dir.path().canonicalize().expect("canonical");
	let png = |w: u32, h: u32| {
		let mut bytes = Vec::new();
		let pixel = stencil_color::Rgba8::new(40, 120, 220, 255);
		let pixels = vec![pixel; (w * h) as usize];
		stencil_image::encode_png(w, h, &pixels, &mut bytes).expect("encodes");
		bytes
	};
	std::fs::create_dir_all(dir.join("img")).expect("a folder");
	std::fs::write(dir.join("img/red box.png"), png(40, 30)).expect("an image");
	std::fs::write(dir.join("wide.png"), png(4000, 400)).expect("a wide image");
	let abs = dir.join("abs.png");
	std::fs::write(&abs, png(20, 20)).expect("an image");
	let data = {
		use stencil_encoding::base64::{Engine as _, STANDARD};
		STANDARD.encode(png(8, 8))
	};
	let text = format!(
		"![relative](img/red%20box.png)\n\n![wide](./wide.png)\n\n![gone](nope.png)\n\n\
		 ![absolute]({abs})\n\n![url](file://{abs})\n\n![inline](data:image/png;base64,{data})\n\n\
		 <img src=\"img/red%20box.png\" alt=\"html\">\n",
		abs = abs.display(),
	);
	let hub = hub();
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, dir.clone(), true));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	app.files.client.in_process(LOCAL, &hub);
	app.files.linked.push((LOCAL, None));
	app.files.local = true;
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.render();
	let file = file_in(&dir, "doc.md", &text);
	open(&mut app, Open::new(file, Where::Default)).expect("a block");

	fn images(ui: &stencil_ui::Document, id: NodeId, out: &mut Vec<NodeId>) {
		if ui.has_class(id, "md-img") {
			out.push(id);
		}
		for &c in ui.children(id) {
			images(ui, c, out);
		}
	}
	let shown = |app: &Tern| {
		let mut found = Vec::new();
		images(&app.ui, app.ui.body(), &mut found);
		found
			.into_iter()
			.map(|el| {
				let alt = app
					.ui
					.attr(el, "aria-label")
					.and_then(|a| a.text())
					.map_or_default(|a| a.into_owned());
				let state = if app.ui.has_class(el, "framed") {
					"drawn"
				} else if app.ui.has_class(el, "missing") {
					"missing"
				} else {
					"loading"
				};
				(alt, state)
			})
			.collect::<Vec<_>>()
	};
	let want = [
		("relative", "drawn"),
		("wide", "drawn"),
		("gone", "missing"),
		("absolute", "drawn"),
		("url", "drawn"),
		("inline", "drawn"),
		("html", "drawn"),
	]
	.map(|(alt, state)| (alt.to_owned(), state));
	let deadline = Instant::now() + Duration::from_secs(10);
	while shown(&app) != want {
		assert!(Instant::now() < deadline, "the images never landed: {:?}", shown(&app));
		// A frame: the hub's answers, the views' ticks (asking for images,
		// landing decodes) and the callbacks they queue.
		poll(&mut app);
		app.render();
		crate::view::stage::tick(&mut app);
		app.ui.run_callbacks();
		app.drain_deferred();
		app.ui.update(0.0);
		thread::sleep(Duration::from_millis(5));
	}

	let mut found = Vec::new();
	images(&app.ui, app.ui.body(), &mut found);
	let wide = app.ui.rect(found[1]).raw();
	let column = app
		.ui
		.parent(found[1])
		.map(|p| app.ui.rect(p).raw())
		.expect("its paragraph");
	assert!(wide.w > 0.0 && wide.w <= column.w, "fits the column: {wide:?} in {column:?}");
	assert!((wide.w / wide.h - 10.0).abs() < 0.2, "keeps its ratio: {wide:?}");
	let gone = found[2];
	let label: String = app
		.ui
		.children(gone)
		.iter()
		.filter(|&&c| app.ui.has_class(c, "md-img-alt"))
		.map(|&c| app.ui.text_content(c))
		.collect();
	assert_eq!(label, "gone", "a missing image shows its alt text");
}

#[test]
fn a_system_open_reveals_the_existing_file_without_replacing_another() {
	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, first) = window_on(&hub, dir.path());
	let other = file_in(dir.path(), "two.txt", "two");
	open_files(&mut app, std::slice::from_ref(&other.path));
	let second = app.session.focus_id().expect("new tab");
	assert_ne!(first, second);
	let tabs = app.session.tabs.len();
	open_files(&mut app, &[dir.path().join("block.md")]);
	assert_eq!(app.session.focus_id(), Some(first));
	assert_eq!(app.session.tabs.len(), tabs);
	assert_eq!(app.session.blocks_showing(&other), [second]);
}

#[test]
fn cpu_profiles_open_as_profiles_and_source_opens_as_a_file() {
	let dir = tempfile::tempdir().expect("tmp");
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, dir.path().to_path_buf(), true));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	app.session.set_wake(stencil_thread::Wake::Noop);
	let path = dir.path().join("capture.CPUPROFILE");
	let file = FileRef::local(&path);
	let id = open(&mut app, Open::new(file.clone(), Where::Tab)).expect("profile");
	until(&mut app, "profile block", |app| app.session.pane(id).and_then(Pane::profile).is_some());
	assert_eq!(
		app.session
			.pane(id)
			.and_then(Pane::profile)
			.map(|b| &b.path),
		Some(&path)
	);
	let source = open_source(&mut app, Open::new(file, Where::Tab)).expect("source");
	assert!(app.session.pane(source).and_then(Pane::file).is_some());
	assert_ne!(source, id);
	assert!(
		associations()
			.file_types
			.iter()
			.any(|f| f.extensions.iter().any(|e| e == "cpuprofile"))
	);
}

#[test]
fn a_local_page_from_the_files_pane_opens_in_a_browser_block() {
	let dir = tempfile::tempdir().expect("tmp");
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, dir.path().to_path_buf(), true));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	// Opens resolve this machine's paths to canonical ones (macOS's
	// `/var` is `/private/var`).
	let path = dir.path().canonicalize().expect("dir").join("index.html");
	std::fs::write(&path, "<h1>hi</h1>").expect("write");
	let url = stencil_os::path::file_url(&path).expect("url");
	app.session.set_wake(stencil_thread::Wake::Noop);
	let file = FileRef::local(&path);
	let page = open_from(&mut app, Open::new(file.clone(), Where::Tab), plugins::Origin::Files)
		.block()
		.expect("page");
	until(&mut app, "browser block", |app| app.session.browser_showing(&url) == Some(page));
	assert_eq!(app.session.browser_showing(&url), Some(page));
	assert!(app.session.pane(page).and_then(Pane::file).is_none());
	// A line asks for the source.
	let mut source = Open::new(file, Where::Tab);
	source.line = Some(1);
	let source = open_from(&mut app, source, plugins::Origin::Files)
		.block()
		.expect("source");
	assert!(app.session.pane(source).and_then(Pane::file).is_some());
}

#[test]
fn owning_hub_routes_the_contents_not_the_suffix_and_never_promotes_markup() {
	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, _) = window_on(&hub(), dir.path());
	let file = file_in(
		dir.path(),
		"report.sqlite",
		r#"{"cells":[],"nbformat":4,"nbformat_minor":5,"metadata":{}}"#,
	);
	let nb = open(&mut app, Open::new(file, Where::Tab)).expect("block");
	until(&mut app, "renamed notebook", |app| {
		app.stage
			.registered::<crate::view::notebook::NotebookView>(nb)
			.is_some()
	});

	let database = dir.path().join("report.ipynb");
	stencil_db::sqlite::conn::Conn::new()
		.open(stencil_db::sqlite::conn::Target::Create(database.clone()), &Default::default())
		.expect("create database");
	let file = FileRef::local(database.canonicalize().expect("canonical"));
	let db = open(&mut app, Open::new(file.clone(), Where::Tab)).expect("block");
	until(&mut app, "renamed database", |app| {
		app.stage
			.registered::<crate::view::sqlite::SqliteView>(db)
			.is_some()
			&& app
				.session
				.pane(db)
				.and_then(Pane::sqlite)
				.is_some_and(|b| b.target.path() == Some(&file.path))
	});

	for (name, text) in [
		("plain.txt", "<html><title>not a page</title></html>"),
		("vector.html", "<svg xmlns=\"http://www.w3.org/2000/svg\"/>"),
	] {
		let file = file_in(dir.path(), name, text);
		let id = open_from(&mut app, Open::new(file, Where::Tab), plugins::Origin::Files)
			.block()
			.expect("block");
		until(&mut app, "markup stays in a file block", |app| app.files.doc_of_block(id).is_some());
		assert!(app.session.pane(id).and_then(Pane::file).is_some());
	}
}

/// A file dropped on a document links relative to the document's folder
/// when they share more than the root.
#[test]
fn dropped_files_link_relative_to_the_document() {
	let dir = Path::new("/Users/me/notes");
	let link = |p: &str| relative_link(dir, Path::new(p));
	assert_eq!(link("/Users/me/notes/img/cat photo.png").as_deref(), Some("img/cat photo.png"));
	assert_eq!(link("/Users/me/Desktop/a.pdf").as_deref(), Some("../Desktop/a.pdf"));
	assert_eq!(link("/Users/you/a.pdf").as_deref(), Some("../../you/a.pdf"));
	assert_eq!(link("/tmp/a.png"), None, "only the root in common");
	assert_eq!(relative_link(dir, Path::new("rel/a.png")), None);
}

/// The web client never reads a video or audio file from a disk or
/// copies it to one: it has neither (`std::env::temp_dir` panics there). A
/// native client reads its own files from disk and copies the rest.
#[test]
fn the_browser_reads_no_host_file_from_disk_nor_copies_it() {
	let remote = LOCAL + 1;
	for (host, revision) in [(LOCAL, false), (LOCAL, true), (remote, false), (remote, true)] {
		assert_eq!(ReadFrom::of(host, revision, true), ReadFrom::Nowhere, "{host} {revision}");
	}
	assert_eq!(ReadFrom::of(LOCAL, false, false), ReadFrom::Disk);
	assert_eq!(ReadFrom::of(LOCAL, true, false), ReadFrom::Copy, "a revision is not on disk");
	assert_eq!(ReadFrom::of(remote, false, false), ReadFrom::Copy);
}

/// A Windows client opens the drive path every way tools write it, not a
/// path on the current drive that does not exist.
#[test]
fn windows_file_urls_keep_their_drive() {
	let text = |url: &str| file_url_text(url, true, |_| true).map(|(path, ..)| path);
	let memo = "C:/Users/山田/メモ.txt";
	for url in [
		"file:///C:/Users/%E5%B1%B1%E7%94%B0/%E3%83%A1%E3%83%A2.txt",
		"file://host/C:/Users/山田/メモ.txt",
		"file://C:/Users/山田/メモ.txt",
	] {
		assert_eq!(text(url).as_deref(), Some(memo), "{url}");
	}
	let eza = r"file://C:\Users\山田\メモ.txt";
	assert_eq!(text(eza).as_deref(), Some(r"C:\Users\山田\メモ.txt"));
	assert_eq!(text(r"file://host/C:\x").as_deref(), Some(r"C:\x"));
	let at = file_url_text("file:///C:/a.rs#L3C9", true, |_| true);
	assert_eq!(at, Some((String::from("C:/a.rs"), Some(3), Some(9))));
	// Elsewhere the first segment is the host.
	let unix = file_url_text("file://C:/x", false, |_| true);
	assert_eq!(unix.map(|(path, ..)| path).as_deref(), Some("/x"));
}

/// The links Lens writes for Windows paths (`file_url_of`) open those
/// paths: a drive path, and a UNC share on its server rather than
/// `\share\…` on the current drive, escapes and all.
#[test]
fn windows_file_urls_round_trip_from_lens() {
	// `me` is this machine; any other name is a server.
	let open = |url: &str| file_url_text(url, true, |server| server != "me");
	let path = |p: &str| {
		let url = stencil_os::path::file_url_of(p.as_bytes(), stencil_os::path::PathStyle::Windows)?;
		open(&url).map(|(path, ..)| path)
	};
	let memo = "C:/Users/山田/メモ #1.txt";
	assert_eq!(path(memo).as_deref(), Some(memo));
	let share = path("//server/share/山田/メモ.txt");
	assert_eq!(share.as_deref(), Some(r"\\server\share\山田\メモ.txt"));
	assert_eq!(path("//サーバ/共有/a.txt").as_deref(), Some(r"\\サーバ\共有\a.txt"));
	let at = open("file://server/share/a.rs#L3");
	assert_eq!(at, Some((String::from(r"\\server\share\a.rs"), Some(3), None)));
	// This machine's own name, `localhost` or none: a path here.
	for url in ["file://me/Users/x", "file://localhost/Users/x", "file:///Users/x"] {
		assert_eq!(open(url).map(|(path, ..)| path).as_deref(), Some("/Users/x"), "{url}");
	}
	// A remote host's pane on a Windows client: the name is that host.
	let remote = file_url_text("file://box/home/me/x", true, |_| false);
	assert_eq!(remote.map(|(path, ..)| path).as_deref(), Some("/home/me/x"));
}

/// A remote document's `~` link is the remote home, not this machine's,
/// and a `..` above it stays for the host's hub to resolve.
#[test]
fn remote_document_links_keep_the_hosts_home() {
	let (host, dir) = (3, Path::new("/home/me/docs"));
	assert_eq!(linked_path(host, dir, "~/notes.md"), Path::new("~/notes.md"));
	assert_eq!(linked_path(host, dir, "~/../file"), Path::new("~/../file"));
	assert_eq!(linked_path(host, dir, "~/a/../../file"), Path::new("~/../file"));
	assert_eq!(linked_path(host, dir, "../a.md"), Path::new("/home/me/a.md"));
	assert_eq!(linked_path(host, dir, "/etc/hosts"), Path::new("/etc/hosts"));
	// On this machine `~` is its home.
	let home = crate::session::home_dir();
	assert_eq!(linked_path(LOCAL, dir, "~/notes.md"), home.join("notes.md"));
}

/// A remote Windows host's path stays whole on a Mac, whose rules call
/// it relative, rather than going under the pane's directory.
#[test]
fn remote_windows_paths_are_absolute_on_any_client() {
	let (host, dir) = (3, Path::new(r"C:\Users\me\proj"));
	let shot = r"C:\Users\me\.cache\tern\attachments\00ab\shot.png";
	assert_eq!(linked_path(host, dir, shot), Path::new(shot));
	// omp's and `file:` URLs' form of a drive path.
	assert_eq!(linked_path(host, dir, "/C:/Users/me/a.png"), Path::new("C:/Users/me/a.png"));
	let unc = r"\\server\share\a.md";
	assert_eq!(linked_path(host, Path::new("/home/me"), unc), Path::new(unc));
	let link = file_url("file:///C:/Users/me/a.rs#L3", host, dir);
	assert_eq!(link, Some((PathBuf::from("C:/Users/me/a.rs"), Some(3), None)));
	let eza = file_url(r"file://C:\Users\me\a.rs", host, dir).map(|(path, ..)| path);
	assert_eq!(eza, Some(PathBuf::from(r"C:\Users\me\a.rs")));
}

/// A page's address follows the paths of the host it is on, whichever
/// machine asks; what its pages cannot load there has none.
#[test]
fn a_remote_pages_address_follows_its_hosts_paths() {
	let url = |path: &str| page_url(&FileRef { host: 3, path: PathBuf::from(path) });
	assert_eq!(url("/home/me/a b.html").as_deref(), Some("file:///home/me/a%20b.html"));
	assert_eq!(url(r"C:\Users\me\r #1.html").as_deref(), Some("file:///C:/Users/me/r%20%231.html"));
	assert_eq!(url("C:/Users/me/r.html").as_deref(), Some("file:///C:/Users/me/r.html"));
	assert_eq!(url(r"\\server\share\r.html"), None);
	assert_eq!(url("~/r.html"), None);
}

/// A window whose daemon attaches after its first frames (one boot
/// started, a stale one replaced) shows the daemon's notes, not empty
/// ones of its own in-process hub.
#[test]
fn a_daemon_attaching_after_the_first_frames_serves_its_notes() {
	let dir = tempfile::tempdir().expect("tmp");
	let socket = crate::daemon::private_socket(dir.path());
	// The daemon's notes: `<socket>.state` → `<socket>.buffers` →
	// `<socket>.notes`.
	let journals = socket.with_added_extension("buffers");
	let notes = crate::files::hub::notes_dir(&journals);
	std::fs::create_dir_all(&notes).expect("notes dir");
	let id = "0123456789abcdef0123456789abcdef";
	std::fs::write(notes.join(format!("{id}.md")), "kept by the daemon\n").expect("note");
	let served = socket.clone();
	stencil_thread::Builder::new("tern-test-daemon", stencil_thread::Qos::User)
		.spawn(move || crate::daemon::serve(&served))
		.expect("daemon thread");

	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, dir.path().to_path_buf(), true));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	app.render();
	let deadline = Instant::now() + Duration::from_secs(5);
	let (client, welcome) = loop {
		match Client::connect_to(&socket) {
			Ok(attached) => break attached,
			Err(error) => assert!(Instant::now() < deadline, "no daemon: {error}"),
		}
		thread::sleep(Duration::from_millis(5));
	};
	app.session.attach(client, welcome);
	app.session.set_wake(stencil_thread::Wake::Noop);
	let block = open(&mut app, Open::new(FileRef::note(LOCAL, id), Where::Default))
		.expect("the note's block");

	let deadline = Instant::now() + Duration::from_secs(10);
	let text = loop {
		poll(&mut app);
		app.render();
		let doc = app.files.doc_of_block(block);
		if let Some(text) = doc
			.filter(|d| d.load == Load::Ready)
			.and_then(|d| d.text.clone())
		{
			break text.borrow().text.to_string();
		}
		assert!(Instant::now() < deadline, "the note never loaded");
		thread::sleep(Duration::from_millis(10));
	};
	assert_eq!(text, "kept by the daemon\n");
}

/// A window whose daemon connection was replaced (Restart session
/// daemon, a reattach) opens files through the new one, though the old
/// connection's loss reaches the file link only after.
#[test]
fn files_open_through_a_replaced_daemon_connection() {
	let dir = tempfile::tempdir().expect("tmp");
	let socket = crate::daemon::private_socket(dir.path());
	let served = socket.clone();
	stencil_thread::Builder::new("tern-test-daemon", stencil_thread::Qos::User)
		.spawn(move || crate::daemon::serve(&served))
		.expect("daemon thread");
	let path = dir.path().join("CHANGELOG.md");
	std::fs::write(&path, "# Changelog\n").expect("file");
	let connect = || {
		let deadline = Instant::now() + Duration::from_secs(5);
		loop {
			match Client::connect_to(&socket) {
				Ok(attached) => break attached,
				Err(error) => assert!(Instant::now() < deadline, "no daemon: {error}"),
			}
			thread::sleep(Duration::from_millis(5));
		}
	};

	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, dir.path().to_path_buf(), true));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	let (old, welcome) = connect();
	app.session.attach(old.clone(), welcome);
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.render();
	// The new connection takes over and the old one closes; its loss is
	// queued for the file link (it hears before the session does).
	let (new, welcome) = connect();
	app.session.attach(new, welcome);
	let deadline = Instant::now() + Duration::from_secs(5);
	while !old.updates().contains(&Update::Lost) {
		assert!(Instant::now() < deadline, "the old connection never closed");
		thread::sleep(Duration::from_millis(5));
	}
	app.render();
	poll(&mut app);

	let block = open(&mut app, Open::new(FileRef::local(&path), Where::Default)).expect("the block");
	let deadline = Instant::now() + Duration::from_secs(10);
	loop {
		poll(&mut app);
		app.render();
		match app.files.doc_of_block(block).map(|d| &d.load) {
			Some(Load::Ready) => break,
			Some(Load::Failed(failure)) => panic!("the file did not open: {failure:?}"),
			_ => assert!(Instant::now() < deadline, "the file never loaded"),
		}
		thread::sleep(Duration::from_millis(10));
	}
}

/// Every block on a file shows it the one way its content settled: a
/// second block on a binary `.obj` (a compiler's object file) shows
/// hex as the first does, not the 3D view the name suggests.
#[test]
fn a_block_opened_on_an_open_file_shows_its_settled_kind() {
	let dir = tempfile::tempdir().expect("tmp");
	let path = dir.path().join("main.obj");
	std::fs::write(&path, b"\x64\x86\x01\0\0\0\0\0\0\0\0\0\0\0\0\0.text\0\0\0").expect("file");
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, dir.path().to_path_buf(), true));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.render();
	let shown = |app: &Tern, id: u64| {
		app.session
			.pane(id)
			.and_then(Pane::file)
			.map(|b| (b.kind, b.mode))
	};
	let file = FileRef::local(&path);
	let first = open(&mut app, Open::new(file.clone(), Where::Default)).expect("the block");
	let deadline = Instant::now() + Duration::from_secs(10);
	while shown(&app, first) != Some((Kind::Hex, Mode::Hex)) {
		assert!(Instant::now() < deadline, "never settled: {:?}", shown(&app, first));
		poll(&mut app);
		app.render();
		thread::sleep(Duration::from_millis(10));
	}

	let second = open(&mut app, Open::new(file, Where::Beside)).expect("a second block");
	app.render();
	assert_ne!(second, first);
	assert_eq!(shown(&app, second), Some((Kind::Hex, Mode::Hex)));
}

#[test]
fn a_text_named_mesh_uses_the_model_renderer_unless_source_was_chosen() {
	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, _) = window_on(&hub(), dir.path());
	let ply = "ply\nformat ascii 1.0\nelement vertex 1\nproperty float x\nproperty float \
	           y\nproperty float z\nend_header\n0 0 0\n";
	for (name, source) in [("model.txt", false), ("source.txt", true)] {
		let file = file_in(dir.path(), name, ply);
		let req = Open::new(file, Where::Beside);
		let id = if source {
			open_source(&mut app, req)
		} else {
			open(&mut app, req)
		}
		.expect("block");
		until(&mut app, "mesh detection", |app| {
			app.session
				.pane(id)
				.and_then(Pane::file)
				.is_some_and(|b| b.kind == Kind::Model)
		});
		let view = super::views::file_handle(&app, id)
			.and_then(|h| h.view(&app.ui))
			.expect("file view");
		assert_eq!(view.mode(), if source { Mode::Text } else { Mode::Model });
	}
}

/// An image without any NUL is still bytes, not the Markdown buffer its
/// name and a text decoder might suggest.
#[test]
fn a_text_named_image_reaches_the_file_blocks_image_renderer() {
	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, _) = window_on(&hub(), dir.path());
	let file = file_in(dir.path(), "notes.md", "P3\n2 1\n255\n255 0 0 0 0 255\n");
	let id = open(&mut app, Open::new(file, Where::Beside)).expect("image block");
	let deadline = Instant::now() + Duration::from_secs(10);
	loop {
		poll(&mut app);
		app.render();
		views::tick(&mut app, &[id], true);
		if let Some(view) = super::views::file_handle(&app, id).and_then(|h| h.view(&app.ui))
			&& view.mode() == Mode::Image
			&& view
				.image_facts(&app.ui)
				.is_some_and(|f| (f.width, f.height) == (2, 1))
		{
			break;
		}
		assert!(Instant::now() < deadline, "the image renderer did not receive the pixels");
		thread::sleep(Duration::from_millis(5));
	}
}

/// The mounted peek reads past the signature window only after inspecting
/// it: even a local movie name or a remote text name can hold a picture.
#[test]
fn a_peek_renders_the_inspected_image_on_its_own_host() {
	use stencil_ui::gfx::Rect;

	use crate::view::quicklook;

	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, _) = window_on(&hub, dir.path());
	let remote = 7;
	app.files.client.in_process(remote, &hub);
	let row = Rect::new(20.0, 120.0, 200.0, 22.0);
	let side = Rect::new(0.0, 0.0, 240.0, 800.0);
	let mut pixels = b"P6\n128 64\n255\n".to_vec();
	pixels.resize(pixels.len() + 128 * 64 * 3, 0x7f);
	for (host, name) in [(LOCAL, "movie.mp4"), (remote, "report.md")] {
		let path = dir.path().join(name);
		std::fs::write(&path, &pixels).expect("picture");
		let file = FileRef { host, path };
		assert!(quicklook::open_row(&mut app, &file, row, side, false));
		let deadline = Instant::now() + Duration::from_secs(10);
		loop {
			poll(&mut app);
			quicklook::tick(&mut app, true);
			if let Some(view) = quicklook::editor(&app).and_then(|h| h.view(&app.ui))
				&& view.mode() == Mode::Image
				&& view
					.image_facts(&app.ui)
					.is_some_and(|f| (f.width, f.height, f.bytes) == (128, 64, pixels.len() as u64))
			{
				break;
			}
			assert!(Instant::now() < deadline, "{name} did not render as the complete image");
			thread::sleep(Duration::from_millis(5));
		}
	}
}

#[test]
fn a_utf16_peek_shows_decoded_text_instead_of_hex() {
	use stencil_ui::gfx::Rect;

	use crate::view::quicklook;

	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, _) = window_on(&hub, dir.path());
	let host = 7;
	app.files.client.in_process(host, &hub);
	let path = dir.path().join("notes.txt");
	let text = "雪と𐐷\r\nété";
	let mut bytes = vec![0xff, 0xfe];
	bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
	std::fs::write(&path, bytes).expect("UTF-16LE fixture");
	assert!(quicklook::open_row(
		&mut app,
		&FileRef { host, path },
		Rect::new(20.0, 120.0, 200.0, 22.0),
		Rect::new(0.0, 0.0, 240.0, 800.0),
		false,
	));
	let deadline = Instant::now() + Duration::from_secs(10);
	loop {
		poll(&mut app);
		quicklook::tick(&mut app, true);
		if let Some(editor) = quicklook::editor(&app)
			&& editor.with(&mut app.ui, |_, view, doc| {
				let Some(doc) = doc else {
					return false;
				};
				assert_eq!(view.mode(), Mode::Text);
				assert_eq!(doc.text.text(0..doc.text.len()).as_ref(), text);
				true
			}) == Some(true)
		{
			break;
		}
		assert!(Instant::now() < deadline, "the preview never decoded UTF-16 text");
		thread::sleep(Duration::from_millis(5));
	}
}

#[test]
fn the_explorer_inspector_reads_a_text_named_picture_beyond_the_text_limit() {
	use crate::view::explorer;

	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, _) = window_on(&hub(), dir.path());
	let gallery = dir.path().join("gallery");
	std::fs::create_dir(&gallery).expect("fixture directory");
	let path = gallery.join("drawing.txt");
	let mut bytes = b"P6\n640 600\n255\n".to_vec();
	bytes.resize(bytes.len() + 640 * 600 * 3, 0x7f);
	std::fs::write(&path, &bytes).expect("picture");

	let id = app.session.open_explorer(Some(gallery), Where::Beside);
	app.session
		.update_explorer(id, |block| block.preview_open = true);
	app.render();
	app.stage
		.registered_mut::<crate::view::explorer::ExplorerView>(id)
		.expect("Files pane")
		.pending_select = Some(path);
	let deadline = Instant::now() + Duration::from_secs(10);
	loop {
		poll(&mut app);
		explorer::poll(&mut app);
		explorer::sync(&mut app, id);
		if let Some(view) = explorer::editor(&app, id)
			&& view.mode() == Mode::Image
			&& view
				.image_facts(&app.ui)
				.is_some_and(|f| (f.width, f.height, f.bytes) == (640, 600, bytes.len() as u64))
		{
			break;
		}
		assert!(Instant::now() < deadline, "the inspector did not render the complete picture");
		thread::sleep(Duration::from_millis(5));
	}
}

/// The menu opened on the text an Explorer previews acts on that text.
#[test]
fn the_explorer_inspectors_menu_selects_the_text_it_shows() {
	use stencil_math::Vec2;
	use stencil_ui::{InputEvent, Pointer, PointerButton, css::Property};

	use crate::view::explorer;

	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, _) = window_on(&hub(), dir.path());
	let notes = dir.path().join("notes");
	std::fs::create_dir(&notes).expect("fixture directory");
	let path = notes.join("todo.txt");
	let text = "first line\nsecond line";
	std::fs::write(&path, text).expect("text");

	let id = app.session.open_explorer(Some(notes), Where::Beside);
	app.session
		.update_explorer(id, |block| block.preview_open = true);
	app.render();
	app.stage
		.registered_mut::<crate::view::explorer::ExplorerView>(id)
		.expect("Files pane")
		.pending_select = Some(path);
	let deadline = Instant::now() + Duration::from_secs(10);
	let preview = loop {
		poll(&mut app);
		explorer::poll(&mut app);
		explorer::sync(&mut app, id);
		if let Some(handle) = explorer::preview_handle(&app, id)
			&& handle.with(&mut app.ui, |_, view, doc| {
				view.mode() == Mode::Text && doc.is_some_and(|doc| doc.text.len() == text.len())
			}) == Some(true)
		{
			break handle;
		}
		assert!(Instant::now() < deadline, "the inspector did not show the text");
		thread::sleep(Duration::from_millis(5));
	};

	let at = MenuContext::Text {
		selection: false,
		target:    None,
		read_only: true,
		block:     false,
		diagram:   false,
	};
	menu(&mut app, id, 400.0, 300.0, &at);
	app.ui.update(2000.0);
	app.ui.update(2300.0);
	let rows = app.ui.query_all(".pop .mi").expect("selector");
	assert!(rows.len() > 1, "there are unchosen rows to observe");
	let row = rows
		.iter()
		.copied()
		.find(|&row| app.ui.text_content(row).contains("Select All"))
		.expect("Select All");
	let Vec2 { x, y } = app.ui.rect(row).raw().center();
	let (button, pointer, mods) = (PointerButton::Primary, Pointer::MOUSE, Modifiers::default());
	for ev in
		[InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods }, InputEvent::PointerUp {
			x,
			y,
			button,
			pointer,
			mods,
		}] {
		app.ui.handle_input(ev);
		app.drain_deferred();
	}
	for time in [2300.0, 2316.0, 2348.0] {
		app.ui.update(time);
		for &other in rows.iter().filter(|&&other| other != row) {
			let opacity = app
				.ui
				.node(other)
				.style()
				.computed
				.number(Property::Opacity);
			assert_eq!(opacity.unwrap_or(1.0), 1.0, "rows stay visible as the menu closes");
		}
	}
	let selected = preview.with(&mut app.ui, |ui, view, doc| {
		let code = view.code().expect("a code view");
		let doc = doc.expect("its text");
		code.with_data(ui, doc, |_, view, doc| view.facts(doc).selected)
	});
	assert_eq!(selected.flatten(), Some(text.chars().count()));
}

#[test]
fn a_disconnected_thumbnail_wakes_files_and_completes_without_a_pane() {
	let dir = tempfile::tempdir().unwrap();
	let mut app = Tern::new(Session::new(Settings::default(), dir.path().to_path_buf(), true));
	let (wake, woke) = flume::bounded(1);
	app.files.set_wake(stencil_thread::Wake::new(move || {
		let _ = wake.try_send(());
	}));
	let file = FileRef { host: 1, path: PathBuf::from("/photos/portrait.jpg") };
	for connected in [false, true] {
		if connected {
			app.files
				.client
				.connect(file.host, &Client::replaying(crate::daemon::wire::VERSION));
		}
		let (reply, result) = flume::bounded(1);
		fetch_thumbnail(&mut app, &file, move |_, png| reply.send(png).unwrap());
		if connected {
			app.files.client.disconnect(file.host);
		}
		woke
			.try_recv()
			.expect("a failed request wakes Files even without a hub reply");
		poll(&mut app);
		assert!(result.try_recv().expect("callback delivered").is_none());
	}
}

/// A file `name` holding `text` in `dir`, by its canonical path.
fn file_in(dir: &Path, name: &str, text: &str) -> FileRef {
	let path = dir.join(name);
	std::fs::write(&path, text).expect("fixture");
	FileRef::local(path.canonicalize().expect("canonical"))
}

/// A window whose files on this machine go to `hub` in process, and a
/// file block in it (on `block.md`) for documents to belong to.
fn window_on(hub: &Arc<crate::files::hub::Hub>, dir: &Path) -> (Tern, u64) {
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, dir.to_path_buf(), true));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	app.files.client.in_process(LOCAL, hub);
	app.files.linked.push((LOCAL, None));
	app.files.local = true;
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.render();
	let file = file_in(dir, "block.md", "");
	let block = open(&mut app, Open::new(file, Where::Default)).expect("a block");
	until(&mut app, "bound document", |app| app.files.doc_of_block(block).is_some());
	(app, block)
}

/// A file opens and shows its text while its folder's `.editorconfig` is
/// slow to read (a sleeping disk, a network mount), then takes its indent.
#[test]
fn a_slow_editorconfig_does_not_hold_the_window() {
	use std::{ffi::CString, os::unix::ffi::OsStrExt as _};

	use stencil_textbuf::encoding::Indent;

	let dir = tempfile::tempdir().unwrap();
	let hub = hub();
	let (mut app, block) = window_on(&hub, dir.path());
	let slow = dir.path().join("slow");
	std::fs::create_dir(&slow).unwrap();
	let config = slow.join(".editorconfig");
	let name = CString::new(config.as_os_str().as_bytes()).unwrap();
	// Opening a FIFO blocks its reader until a writer comes.
	// SAFETY: `name` is a live, NUL-terminated path; mkfifo retains no
	// pointer.
	assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
	let (shown, answer) = flume::bounded::<()>(1);
	// Answers once the window shows the text, or after a while so that a
	// window stuck in the read fails instead of hanging.
	let disk = stencil_thread::Builder::new("slow-disk", stencil_thread::Qos::User)
		.spawn(move || {
			let in_time = answer.recv_timeout(Duration::from_secs(5)).is_ok();
			std::fs::write(&config, "root = true\n[*]\nindent_style = space\nindent_size = 3\n")
				.unwrap();
			in_time
		})
		.unwrap();

	let file = file_in(&slow, "main.rs", "fn main() {}\n");
	open(&mut app, Open::new(file.clone(), Where::Replace(block))).expect("a block");
	until(&mut app, "the text", |app| open_text(app, &file).is_some());
	let _ = shown.send(());
	assert!(disk.join().unwrap(), "the window waited for .editorconfig");
	until(&mut app, "the .editorconfig indent", |app| {
		open_text(app, &file)
			.is_some_and(|(_, meta)| meta.indent == Indent::Spaces(3) && meta.tab_width == 3)
	});
}

/// A followed link's file is looked up off the window's thread, so a disk or
/// mount slow to answer leaves the window running, and what it names is
/// opened from the link's pane once the answer lands.
#[cfg(all(desktop, unix))]
#[test]
fn a_followed_link_does_not_wait_for_the_disk() {
	let dir = tempfile::tempdir().expect("tmp");
	let root = dir.path().canonicalize().expect("dir");
	let (mut app, block) = window_on(&hub(), &root);
	let follow = |app: &mut Tern, target: &Path| {
		let target = target.to_string_lossy();
		let asked = Instant::now();
		crate::view::follow_link(
			app,
			block,
			&target,
			Modifiers::default(),
			true,
			crate::view::LinkOrigin::InApp,
		);
		asked.elapsed()
	};
	let shown = |app: &Tern, file: &FileRef| !app.session.blocks_showing(file).is_empty();

	let file = file_in(&root, "linked.txt", "linked");
	let alias = root.join("alias.txt");
	std::os::unix::fs::symlink(&file.path, &alias).expect("alias");
	let took = follow(&mut app, &alias);
	assert!(!shown(&app, &file), "looked up on the window's thread, which took {took:?}");
	until(&mut app, "the linked file", |app| shown(app, &file));

	let elsewhere = tempfile::tempdir().expect("tmp");
	let folder = elsewhere.path().canonicalize().expect("folder");
	follow(&mut app, &folder);
	until(&mut app, "the linked folder in the Files pane", |app| {
		app.session
			.files
			.root()
			.is_some_and(|r| r.key.path == folder)
	});

	let panes = app.session.panes.len();
	follow(&mut app, &root.join("gone.txt"));
	let missing = stencil_i18n::tr!("core.view.file_not_found");
	until(&mut app, "the missing file's toast", |app| {
		let ui = &app.ui;
		ui.children(ui.body())
			.iter()
			.any(|&n| ui.has_class(n, "toast") && ui.text_content(n).contains(missing.as_ref()))
	});
	assert_eq!(app.session.panes.len(), panes, "a missing file opens nothing");
}

/// A function that calls itself, one nobody calls and a call from outside,
/// where the mock language server expects them.
const TWICE: &str =
	"/*🙂*/ fn twice() {\n    twice();\n}\nfn unused() {}\nfn main() { twice(); }\n";

/// A window on a file `name` holding [`TWICE`] in `root`, focused and served
/// by the mock language server, which answers by the file's name.
fn window_on_source(hub: &Arc<crate::files::hub::Hub>, root: &Path, name: &str) -> (Tern, u64) {
	use crate::view::commands::Command;

	std::fs::write(root.join("Cargo.toml"), "").expect("fixture");
	let file = file_in(root, name, TWICE);
	let (mut app, block) = window_on(hub, root);
	app.session.settings.lsp.servers = crate::files::tests::mock_lsp().servers;
	app.session.settings.lsp.idle_timeout_secs = 0;
	open(&mut app, Open::new(file, Where::Replace(block))).expect("source editor");
	app.render();
	until(&mut app, "ready language server", |app| {
		lsp::supports(app, block, Command::LspGoToDefinition)
			&& views::code_handle(app, block).is_some()
	});
	views::code_handle(&app, block)
		.expect("a code view")
		.focus(&mut app.ui);
	(app, block)
}

/// The caret of file block `id`'s code view, in bytes.
fn code_head(app: &Tern, id: u64) -> usize {
	views::code_handle(app, id)
		.expect("a code view")
		.view(&app.ui)
		.expect("mounted")
		.primary_head()
}

/// Puts the caret of file block `id`'s code view at byte `at`.
fn set_code_head(app: &mut Tern, id: u64, at: usize) {
	let doc = app.files.doc_of_block(id).expect("a document");
	let text = doc.text.as_ref().expect("its text");
	views::code_handle(app, id)
		.expect("a code view")
		.with_view(&mut app.ui, |ui, view| view.set_caret(ui, &text.borrow(), at));
}

/// A hub without journals.
fn hub() -> Arc<crate::files::hub::Hub> {
	Arc::new(crate::files::hub::Hub::start(None).expect("hub"))
}

/// Polls `app` until `done` holds.
fn until(app: &mut Tern, what: &str, done: impl Fn(&Tern) -> bool) {
	let deadline = Instant::now() + Duration::from_secs(10);
	while !done(app) {
		assert!(Instant::now() < deadline, "gave up waiting for {what}");
		poll(app);
		app.render();
		thread::sleep(Duration::from_millis(5));
	}
}

/// Polls another window's `files` until it hears an event `done` accepts.
fn hear(files: &mut client::Files, what: &str, done: impl Fn(&FileEvent) -> bool) {
	let deadline = Instant::now() + Duration::from_secs(10);
	loop {
		let heard: Vec<FileEvent> = files.poll().collect();
		if heard.iter().any(&done) {
			return;
		}
		assert!(Instant::now() < deadline, "gave up waiting for {what}");
		thread::sleep(Duration::from_millis(5));
	}
}

/// Whether handle `h`'s document loaded.
fn loaded(app: &Tern, h: DocHandle) -> bool {
	document(app, h).is_some_and(|s| s.load == Load::Ready)
}

/// Handle `h`'s text.
fn text_of(app: &Tern, h: DocHandle) -> Option<String> {
	document(app, h)?.text.map(|t| t.to_string())
}

#[test]
fn plugin_commands_scoped_to_files_apply_in_the_editor_but_not_its_fields() {
	use stencil_ui::Tag;

	use crate::plugins::focused_block;

	let dir = tempfile::tempdir().unwrap();
	let (mut app, block) = window_on(&hub(), dir.path());
	until(&mut app, "loaded document", |app| {
		app.files
			.doc_of_block(block)
			.is_some_and(|doc| doc.load == Load::Ready)
	});
	for mode in [Mode::Source, Mode::Rendered] {
		app.session.set_file_mode(block, mode);
		app.render();
		crate::view::stage::focus_grid(&mut app);
		assert_eq!(focused_block(&app), Some("file"), "{mode:?}");
	}
	let root = app.stage.pane_root(block).unwrap();
	let field = app.ui.create(Tag::Input);
	app.ui.append(root, field);
	app.ui.focus(field);
	assert_eq!(focused_block(&app), None, "a text field in the block");
}

#[test]
fn plugin_keys_leave_a_files_typing_and_its_editors_own_keys_alone() {
	use std::cell::Cell;

	use stencil_ui::{EventKind, InputEvent, Key, Modifiers};

	use crate::view::keys;

	let dir = tempfile::tempdir().unwrap();
	let (mut app, block) = window_on(&hub(), dir.path());
	until(&mut app, "loaded document", |app| {
		app.files
			.doc_of_block(block)
			.is_some_and(|doc| doc.load == Load::Ready)
	});
	app.session.set_file_mode(block, Mode::Source);
	let plugin = tempfile::tempdir().unwrap();
	crate::plugins::load_entry(
		&mut app,
		plugin.path(),
		"probe",
		r#"
		local tern = require("tern")
		tern.command({id = "mark", title = "Mark", block = "file",
			keys = {"cmd+alt+shift+z", "ctrl+alt+shift+z"},
			run = function(cx) cx:toast("info", "marked") end})
	"#,
	);
	app.session
		.settings
		.keybinds
		.insert("j".into(), crate::settings::Binding::One("plugin.probe.mark".into()));
	keys::apply(&mut app);
	// Whether the key was taken from the host's text input, and whether the
	// command ran by now.
	let press = |app: &mut Tern, key: char, mods: Modifiers| {
		app.render();
		crate::view::stage::focus_grid(app);
		keys::publish(app);
		let taken = app.ui.handle_input(InputEvent::KeyDown {
			key: Key::Char(key),
			mods,
			repeat: false,
			physical: Default::default(),
		});
		app.drain_deferred();
		app.render();
		let ui = &app.ui;
		let ran = ui
			.children(ui.body())
			.iter()
			.any(|&node| ui.has_class(node, "toast") && ui.text_content(node) == "marked");
		(taken, ran)
	};
	assert_eq!(
		press(&mut app, 'j', Modifiers::default()),
		(false, false),
		"a recorded character is typed"
	);

	// A default key runs unless the block ran a key of its own on it; Vim's
	// Normal mode, which takes every key, has none on this one.
	let free = Modifiers { primary: true, alt: true, shift: true, ..Modifiers::default() };
	toggle_vim_mode(&mut app);
	let own = Rc::new(Cell::new(true));
	let root = app.stage.pane_root(block).unwrap();
	let owns = Rc::clone(&own);
	app.ui.on(root, EventKind::KeyDown, move |_, ev| {
		if owns.get() {
			ev.prevent();
		}
	});
	assert!(!press(&mut app, 'z', free).1, "the block's own key");
	own.set(false);
	assert_eq!(press(&mut app, 'z', free), (true, true));
}

#[test]
fn language_server_follows_the_focused_source_not_its_neighbours() {
	use lsp::{Status, focused_server};
	use stencil_lsp::ServerStatus;

	let dir = tempfile::tempdir().unwrap();
	let (mut app, left) = window_on(&hub(), dir.path());
	app.session.set_file_mode(left, Mode::Rendered);
	assert!(focused_server(&app).is_none());
	app.session.set_file_mode(left, Mode::Source);
	let doc = app.files.doc_of_block(left).unwrap().id;
	lsp::on_status(
		&mut app,
		doc,
		"marksman".into(),
		"markdown".into(),
		"/project".into(),
		ServerStatus::Error("server exited".into()),
		None,
	);

	// Focus moves before the second document is bound. Same language, same
	// host, but no report for this file yet.
	let other = FileRef::local(dir.path().join("two.MD"));
	let right = app
		.session
		.open_file(&Open::new(other, Where::Beside))
		.unwrap()
		.id;
	app.session.set_file_mode(right, Mode::Source);
	let waiting = focused_server(&app).unwrap();
	assert_eq!((waiting.block, waiting.state, waiting.server), (right, Status::Waiting, None));
	app.session.focus(left);
	let failed = focused_server(&app).unwrap();
	assert_eq!((failed.block, failed.host, failed.language), (left, LOCAL, "markdown"));
	assert_eq!(
		(failed.state, failed.server, failed.workspace, failed.error),
		(Status::Error, Some("marksman"), Some("/project"), Some("server exited"))
	);
	app.files.client.disconnect(LOCAL);
	let disconnected = focused_server(&app).unwrap();
	assert!(!disconnected.online);
	assert_eq!((disconnected.state, disconnected.error), (Status::Waiting, None));

	let unsupported = FileRef::local(dir.path().join("plain.txt"));
	app.session
		.open_file(&Open::new(unsupported, Where::Replace(left)))
		.unwrap();
	assert!(focused_server(&app).is_none());
}

#[test]
fn lsp_definition_lands_on_the_symbol_in_loaded_and_unopened_files() {
	use stencil_lsp::{
		types::{Location, Position, Range},
		uri::path_to_uri,
	};

	let dir = tempfile::tempdir().unwrap();
	let (mut app, origin) = window_on(&hub(), dir.path());
	let source = "\t/*🦀*/ int answer;\n\tint other;\n";
	let file = file_in(dir.path(), "symbols.txt", source);
	let location = |line, character| {
		let pos = Position::new(line, character);
		Location { uri: path_to_uri(&file.path), range: Range::new(pos, pos) }
	};
	let head = |app: &Tern, id| {
		super::views::code_handle(app, id)?
			.view(&app.ui)
			.map(|code| code.primary_head())
	};

	lsp::jump_to_location(&mut app, origin, LOCAL, &location(0, 12), false);
	let target = focused(&app).unwrap();
	until(&mut app, "definition in newly opened source", |app| {
		head(app, target) == source.find("answer")
	});
	assert_eq!(app.files.doc_of_block(target).unwrap().file, file);

	lsp::jump_to_location(&mut app, target, LOCAL, &location(1, 5), false);
	assert_eq!(head(&app, target), source.find("other"));
	lsp::jump_to_location(&mut app, target, LOCAL, &location(0, 12), true);
	let beside = focused(&app).unwrap();
	assert_ne!(beside, target);
	assert_eq!(head(&app, beside), source.find("answer"));
	assert_eq!(head(&app, target), source.find("other"));
}

/// The palette's Search scope finds a line through the hub, marks the
/// match and opens the file at it.
#[test]
fn project_search_lists_matching_lines_and_opens_the_file_at_one() {
	use super::super::palette::{self, Scope};

	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, _) = window_on(&hub, dir.path());
	file_in(dir.path(), "notes.txt", "alpha\nbeta needle\n");
	palette::open_scope(&mut app, Scope::Search);
	palette::set_query(&mut app, "needle");
	let deadline = Instant::now() + Duration::from_secs(10);
	let rows = loop {
		poll(&mut app);
		let rows = palette::find(&mut app, Scope::Search, "needle");
		if !rows.is_empty() {
			break rows;
		}
		assert!(Instant::now() < deadline, "gave up waiting for the search");
		thread::sleep(Duration::from_millis(5));
	};
	let row = &rows[0];
	assert_eq!(rows.len(), 1);
	assert_eq!((row.group.as_str(), row.label.as_str()), ("notes.txt", "beta needle"));
	assert_eq!((row.sub.as_str(), &row.marks[..]), ("line 2", &[5, 6, 7, 8, 9, 10][..]));
	palette::run_found(&mut app, row, "needle");
	let opened = app
		.session
		.panes
		.iter()
		.filter_map(Pane::file)
		.find(|b| b.file.name() == "notes.txt")
		.expect("the file opened");
	assert_eq!(opened.goto, Some((1, 5)));
}

/// Typing on in the palette's Search scope keeps the last rows listed
/// while the new search runs, then lists its own.
#[test]
fn palette_search_keeps_the_last_rows_until_the_next_search_ends() {
	use super::super::palette::{self, Scope};

	fn labels(app: &mut Tern) -> Vec<String> {
		palette::find(app, Scope::Search, "")
			.into_iter()
			.map(|row| row.label)
			.collect()
	}
	fn listed(app: &mut Tern, want: &[&str]) {
		let deadline = Instant::now() + Duration::from_secs(10);
		while labels(app) != want {
			assert!(Instant::now() < deadline, "gave up waiting for {want:?}");
			poll(app);
			thread::sleep(Duration::from_millis(5));
		}
	}

	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, _) = window_on(&hub, dir.path());
	file_in(dir.path(), "engine.rs", "QuantumCore\nQuantumCell\n");
	palette::open_scope(&mut app, Scope::Search);
	palette::set_query(&mut app, "Quantum");
	listed(&mut app, &["QuantumCore", "QuantumCell"]);

	palette::set_query(&mut app, "QuantumCo");
	assert_eq!(labels(&mut app), ["QuantumCore", "QuantumCell"], "the last rows stay listed");
	listed(&mut app, &["QuantumCore"]);
}

/// The project search's Tab moves between the fields that show, wrapping
/// past the hidden filters, and each field's edits reach what it asks,
/// after the redraws its edits caused too.
#[test]
fn project_search_tab_cycles_the_shown_fields_and_routes_their_edits() {
	use stencil_ui::{InputEvent, Key, Modifiers};

	use super::super::search as search_view;

	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, _) = window_on(&hub, dir.path());
	search_view::open(&mut app, Some("needle".into()));
	search_view::open_replace(&mut app);
	let replace = app.ui.focused().expect("Replace on a seeded search");
	app.ui.handle_input(InputEvent::Text("thread".into()));
	app.drain_deferred();
	let state = search_view::state(&app).expect("open");
	assert_eq!(state["replacement"], "thread");
	assert_eq!(state["query"], "needle");

	let tab = |app: &mut Tern, mods| {
		app.ui.handle_input(InputEvent::KeyDown {
			key: Key::Tab,
			mods,
			repeat: false,
			physical: Default::default(),
		});
		app.drain_deferred();
	};
	tab(&mut app, Modifiers::default());
	let query = app
		.ui
		.focused()
		.expect("Tab wraps past the closed glob fields");
	assert_eq!(app.ui.input_value(query), "needle");
	tab(&mut app, Modifiers { shift: true, ..Modifiers::default() });
	assert_eq!(app.ui.focused(), Some(replace));
	// Tab selects the field's text, so typing replaces it.
	app.ui.handle_input(InputEvent::Text("s".into()));
	app.drain_deferred();
	assert_eq!(search_view::state(&app).expect("open")["replacement"], "s");
}

/// The project search streams the matches in; ⏎ in the query opens the
/// first one at its line and puts the bar away.
#[test]
fn project_search_streams_matches_and_enter_opens_the_first() {
	use stencil_ui::{InputEvent, Key, Modifiers};

	use super::super::search as search_view;

	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, _) = window_on(&hub, dir.path());
	file_in(
		dir.path(),
		"engine.rs",
		"pub struct QuantumCore {}\nimpl QuantumCore {\n\tpub fn ignite_core(&self) {}\n}\n",
	);
	search_view::open(&mut app, Some(String::from("QuantumCore")));
	until(&mut app, "project search results", |app| {
		search_view::state(app).is_some_and(|s| s["done"] == true)
	});
	let state = search_view::state(&app).expect("open");
	assert_eq!(state["query"], "QuantumCore");
	assert_eq!(state["matches"], 2);
	app.ui.handle_input(InputEvent::KeyDown {
		key:      Key::Enter,
		mods:     Modifiers::default(),
		repeat:   false,
		physical: Default::default(),
	});
	app.drain_deferred();
	assert!(!search_view::is_open(&app), "opening a match puts the bar away");
	let opened = app
		.session
		.panes
		.iter()
		.filter_map(Pane::file)
		.find(|b| b.file.name() == "engine.rs")
		.expect("engine.rs opened");
	assert_eq!(opened.goto, Some((0, 11)), "at the first match");
}

/// Typing on in the project search keeps the last matches listed while
/// the new search runs, then lists its own, none included.
#[test]
fn project_search_keeps_the_last_matches_until_the_next_search_ends() {
	use super::super::search as search_view;

	let matches = |app: &Tern| search_view::state(app).expect("open")["matches"].as_u64();
	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, _) = window_on(&hub, dir.path());
	file_in(dir.path(), "engine.rs", "QuantumCore\nQuantumCell\n");
	search_view::open(&mut app, Some(String::from("Quantum")));
	until(&mut app, "the first search", search_view::settled);
	assert_eq!(matches(&app), Some(2));

	search_view::open(&mut app, Some(String::from("QuantumCo")));
	assert!(!search_view::settled(&app));
	assert_eq!(matches(&app), Some(2), "the last matches stay listed");
	until(&mut app, "the second search", search_view::settled);
	assert_eq!(matches(&app), Some(1));

	search_view::open(&mut app, Some(String::from("QuantumX")));
	assert_eq!(matches(&app), Some(1), "the last matches stay listed");
	until(&mut app, "a search matching nothing", search_view::settled);
	assert_eq!(matches(&app), Some(0));
}

/// The palette's Workspace Symbols scope indexes symbols and opens the
/// file at the symbol.
#[test]
fn workspace_symbols_jump_to_the_symbol() {
	use super::super::palette::{self, Scope};

	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, _) = window_on(&hub, dir.path());
	file_in(
		dir.path(),
		"engine.rs",
		"pub struct QuantumCore {}\nimpl QuantumCore {\n\tpub fn ignite_core(&self) {}\n}\n",
	);
	palette::open_scope(&mut app, Scope::WorkspaceSymbols);
	palette::set_query(&mut app, "ignite");
	let deadline = Instant::now() + Duration::from_secs(10);
	let rows = loop {
		poll(&mut app);
		let rows = palette::find(&mut app, Scope::WorkspaceSymbols, "ignite");
		if !rows.is_empty() {
			break rows;
		}
		assert!(Instant::now() < deadline, "gave up waiting for workspace symbols");
		thread::sleep(Duration::from_millis(5));
	};
	assert_eq!(rows[0].label, "ignite_core");
	palette::run_found(&mut app, &rows[0], "ignite");
	let opened = app
		.session
		.panes
		.iter()
		.filter_map(Pane::file)
		.find(|b| b.file.name() == "engine.rs")
		.expect("engine.rs opened");
	assert_eq!(opened.goto.map(|(line, _)| line), Some(2));
}

/// One block holds a document on each of two files, each saving its
/// own file.
#[test]
fn a_block_holds_documents_on_two_files() {
	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, block) = window_on(&hub, dir.path());
	let a = file_in(dir.path(), "a.md", "alpha\n");
	let b = file_in(dir.path(), "b.md", "beta\n");
	let ha = open_document(&mut app, block, &a, false);
	let hb = open_document(&mut app, block, &b, false);
	assert_ne!(ha, hb);
	assert_eq!(open_document(&mut app, block, &a, false), ha);
	until(&mut app, "both loads", |app| loaded(app, ha) && loaded(app, hb));
	assert_eq!(text_of(&app, ha).as_deref(), Some("alpha\n"));
	assert_eq!(text_of(&app, hb).as_deref(), Some("beta\n"));

	replace_document(&mut app, ha, "alpha 2\n");
	save_document(&mut app, ha, None, None, false);
	until(&mut app, "the save", |app| {
		document_save_state(app, ha) == SaveState::Saved { created: false }
	});
	assert_eq!(std::fs::read_to_string(&a.path).expect("a"), "alpha 2\n");
	assert_eq!(std::fs::read_to_string(&b.path).expect("b"), "beta\n");
	assert_eq!(document_save_state(&app, hb), SaveState::Idle);
	assert!(document(&app, ha).is_some_and(|s| s.clean));
}

/// A handle and a file block on one file share its document: the
/// handle's change shows in the block, without an undo entry there.
#[test]
fn a_handle_and_a_file_block_share_one_document() {
	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, block) = window_on(&hub, dir.path());
	let file = file_in(dir.path(), "shared.md", "one\n");
	let shown = open(&mut app, Open::new(file.clone(), Where::Beside)).expect("a file block");
	let h = open_document(&mut app, block, &file, true);
	until(&mut app, "the load", |app| loaded(app, h));
	let doc = app.files.doc_of_handle(h).map(|d| d.id);
	assert!(doc.is_some());
	assert_eq!(app.files.doc_of_block(shown).map(|d| d.id), doc);

	let state = document(&app, h).expect("open");
	let changes = ChangeSet::insert(state.text.as_ref().map_or_default(Rope::len), 0, "zero\n");
	change_document(&mut app, h, state.version, &changes).expect("the change");
	assert!(
		change_document(&mut app, h, state.version, &changes).is_err(),
		"a change against an old version is refused"
	);
	let text = app
		.files
		.doc_of_block(shown)
		.and_then(|d| d.text.clone())
		.expect("the block's text");
	assert_eq!(text.borrow().text.to_string(), "zero\none\n");
	assert!(text.borrow_mut().undo().is_none(), "no undo entry in the block");
	assert!(!document(&app, h).expect("open").clean);
	assert!(
		app.session
			.pane(shown)
			.and_then(Pane::file)
			.is_some_and(|b| b.dirty)
	);
}

/// A handle's save over a change on disk reports `Changed` to the
/// handle alone (no Overwrite? box), and overwrites with its hash.
#[test]
fn a_save_over_an_outside_change_reports_changed() {
	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, block) = window_on(&hub, dir.path());
	let file = file_in(dir.path(), "c.md", "x\n");
	let h = open_document(&mut app, block, &file, false);
	until(&mut app, "the load", |app| loaded(app, h));
	replace_document(&mut app, h, "mine\nx\n");
	std::fs::write(&file.path, "theirs\n").expect("outside write");
	save_document(&mut app, h, None, None, false);
	assert_eq!(document_save_state(&app, h), SaveState::Saving);
	until(&mut app, "the save's answer", |app| document_save_state(app, h) != SaveState::Saving);
	let SaveState::Changed(disk) = document_save_state(&app, h) else {
		panic!("not a conflict: {:?}", document_save_state(&app, h));
	};
	assert!(app.files.asking.is_empty(), "no Overwrite? box for a handle's save");
	assert!(
		app.files
			.doc_of_handle(h)
			.is_some_and(|d| d.save_failed.is_none())
	);

	save_document(&mut app, h, None, Some(disk.hash), false);
	until(&mut app, "the overwrite", |app| {
		matches!(document_save_state(app, h), SaveState::Saved { .. })
	});
	assert_eq!(std::fs::read_to_string(&file.path).expect("read"), "mine\nx\n");
}

/// A second save can report a newer outside edit before the first question
/// is answered. Overwrite in the first must not authorize the newer edit.
#[test]
fn an_overwrite_answer_only_covers_the_disk_change_it_reported() {
	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, _) = window_on(&hub, dir.path());
	let file = file_in(dir.path(), "note.md", "original\n");
	let shown = open(&mut app, Open::new(file.clone(), Where::Beside)).expect("a file block");
	let h = open_document(&mut app, shown, &file, false);
	until(&mut app, "the load", |app| loaded(app, h));
	replace_document(&mut app, h, "mine\n");
	until(&mut app, "the edit", |app| loses_text(app, shown));

	for outside in ["theirs\n", "a later edit\n"] {
		std::fs::write(&file.path, outside).expect("outside write");
		save_block(&mut app, shown).expect("a document");
		until(&mut app, "the save's answer", |app| !saving(app));
	}
	let first = app.system.dialogs().next().expect("an overwrite question");
	let overwrite = DialogResult::Message { button: 0, checked: false };
	stencil_window::system::answer_dialog(&mut app, first, overwrite);
	until(&mut app, "the overwrite's answer", |app| !saving(app));
	assert_eq!(std::fs::read_to_string(&file.path).expect("read"), "a later edit\n");
}

/// Another window's save reaches a handle as a disk change.
#[test]
fn another_windows_save_moves_the_disk_sequence() {
	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, block) = window_on(&hub, dir.path());
	let file = file_in(dir.path(), "notes.md", "one\n");
	let h = open_document(&mut app, block, &file, false);
	until(&mut app, "the load", |app| loaded(app, h));
	let seq = document(&app, h).expect("open").disk_seq;

	let mut other = client::Files::new();
	other.in_process(LOCAL, &hub);
	let doc = other.open(&file, false);
	hear(&mut other, "the other window's load", |e| matches!(e, FileEvent::Loaded { .. }));
	other.edit(doc, &ChangeSet::insert(4, 4, "two\n"));
	other.save(doc, None, None);
	hear(&mut other, "the other window's save", |e| matches!(e, FileEvent::Saved { .. }));

	until(&mut app, "the save here", |app| document(app, h).is_some_and(|s| s.disk_seq > seq));
	let state = document(&app, h).expect("open");
	assert_eq!(state.text.map(|t| t.to_string()).as_deref(), Some("one\ntwo\n"));
	assert!(state.clean);
	assert_eq!(document_save_state(&app, h), SaveState::Idle);
}

/// A hub that lost its buffers (a restart) reopens each file: the bar
/// shows only where the window's unsaved text and the disk both changed.
#[test]
fn a_reopened_file_raises_the_bar_only_over_a_real_conflict() {
	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, block) = window_on(&hub(), dir.path());
	let names = ["same.md", "theirs.md", "mine.md", "both.md"];
	let files: Vec<FileRef> = names
		.iter()
		.map(|n| file_in(dir.path(), n, "x\n"))
		.collect();
	let handles: Vec<DocHandle> = files
		.iter()
		.map(|f| open_document(&mut app, block, f, false))
		.collect();
	until(&mut app, "the loads", |app| handles.iter().all(|&h| loaded(app, h)));
	replace_document(&mut app, handles[2], "mine\nx\n");
	replace_document(&mut app, handles[3], "mine\nx\n");
	let seqs: Vec<u64> = handles
		.iter()
		.map(|&h| document(&app, h).expect("open").disk_seq)
		.collect();
	app.files.client.disconnect(LOCAL);
	std::fs::write(&files[1].path, "theirs\n").expect("outside write");
	std::fs::write(&files[3].path, "theirs\n").expect("outside write");
	app.files.client.in_process(LOCAL, &hub());
	until(&mut app, "the reopens", |app| {
		handles.iter().zip(&seqs).all(|(&h, &seq)| {
			app.files
				.doc_of_handle(h)
				.is_some_and(|d| d.disk_seq > seq && d.mine.is_none() && d.load == Load::Ready)
		})
	});
	let seen: Vec<(String, Bar, bool, bool)> = handles
		.iter()
		.map(|&h| {
			let d = app.files.doc_of_handle(h).expect("open");
			let state = document(&app, h).expect("open");
			(text_of(&app, h).expect("text"), d.bar, state.clean, d.updated.is_some())
		})
		.collect();
	let expected = [
		(String::from("x\n"), Bar::None, true, false),
		(String::from("theirs\n"), Bar::None, true, true),
		(String::from("mine\nx\n"), Bar::None, false, false),
		(String::from("mine\nx\n"), Bar::Conflict, false, false),
	];
	assert_eq!(seen, expected, "{names:?}");
}

/// A document stays open while a file block or a handle binds it, and
/// closes with the last; a handle goes with its block.
#[test]
fn closing_the_last_binder_closes_the_document() {
	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, block) = window_on(&hub, dir.path());
	let file = file_in(dir.path(), "kept.md", "kept\n");
	let shown = open(&mut app, Open::new(file.clone(), Where::Beside)).expect("a file block");
	// A block that stays, so the window keeps a pane.
	let rest = file_in(dir.path(), "rest.md", "");
	open(&mut app, Open::new(rest, Where::Beside)).expect("another block");
	let h = open_document(&mut app, block, &file, false);
	until(&mut app, "the load", |app| loaded(app, h));
	let doc = app.files.doc_of_handle(h).map(|d| d.id).expect("bound");
	assert_eq!(app.files.doc_of_block(shown).map(|d| d.id), Some(doc));
	let open_doc = |app: &Tern| app.files.docs.iter().any(|d| d.id == doc);

	app.session.close_pane(shown);
	app.render();
	assert!(open_doc(&app), "the handle keeps it open");
	close_document(&mut app, h);
	assert!(!open_doc(&app), "closed with its last binder");
	assert!(document(&app, h).is_none());

	let again = open_document(&mut app, block, &file, false);
	until(&mut app, "the load again", |app| loaded(app, again));
	app.session.close_pane(block);
	app.render();
	assert!(document(&app, again).is_none(), "gone with its block");
	assert!(app.files.docs.iter().all(|d| d.file != file));
}

/// Closing a tab whose blocks hold unsaved text asks once about all of
/// them; Save writes each file, and the tab closes once they are written.
#[test]
fn closing_a_tab_writes_each_unsaved_file_before_it_closes() {
	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, _) = window_on(&hub, dir.path());
	app.session.settings.confirm_close = crate::settings::ConfirmClose::Never;
	app.session.new_tab();
	let files = [file_in(dir.path(), "a.md", "alpha\n"), file_in(dir.path(), "b.md", "beta\n")];
	let mut handles = Vec::new();
	for file in &files {
		let shown = open(&mut app, Open::new(file.clone(), Where::Beside)).expect("a file block");
		handles.push(open_document(&mut app, shown, file, false));
	}
	until(&mut app, "the loads", |app| handles.iter().all(|&h| loaded(app, h)));
	for &h in &handles {
		replace_document(&mut app, h, "edited\n");
	}
	let tab = app.session.tab().map(|t| t.id).expect("the new tab");
	let open_tab = |app: &Tern| app.session.tabs.iter().any(|t| t.id == tab);

	assert_eq!(guard::close(&mut app, guard::Target::Tab(tab)), guard::Closing::Asking);
	let [id] = app.system.dialogs().collect::<Vec<_>>()[..] else {
		panic!("one question about both files");
	};
	assert!(open_tab(&app), "nothing closes before the answer");
	let save = DialogResult::Message { button: 0, checked: false };
	stencil_window::system::answer_dialog(&mut app, id, save);
	until(&mut app, "the tab closing once its files are written", |app| !open_tab(app));
	for file in &files {
		assert_eq!(std::fs::read_to_string(&file.path).expect("the file"), "edited\n");
	}
}

#[test]
fn closing_after_undo_to_disk_does_not_ask_to_save() {
	use stencil_ui::{EditCommand, InputEvent};

	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, _) = window_on(&hub, dir.path());
	app.session.settings.confirm_close = crate::settings::ConfirmClose::Never;
	let file = file_in(dir.path(), "sample.txt", "original\n");
	let block = open(&mut app, Open::new(file.clone(), Where::Beside)).expect("a file block");
	let h = open_document(&mut app, block, &file, false);
	until(&mut app, "the load", |app| loaded(app, h) && views::code_handle(app, block).is_some());
	let root = views::file_handle(&app, block).expect("editor").root();
	let dirty_dot = |app: &Tern| {
		!app
			.ui
			.query_all_in(root, ".ed-dirty.on")
			.expect("selector")
			.is_empty()
	};

	let code = views::code_handle(&app, block).expect("a code view");
	code.focus(&mut app.ui);
	app.ui
		.handle_input(InputEvent::Text(String::from("edited")));
	app.drain_deferred();
	assert!(dirty_dot(&app), "different text needs saving");
	let command = |app: &mut Tern, command| {
		app.ui.handle_input(InputEvent::Command(command));
		app.drain_deferred();
	};
	command(&mut app, EditCommand::Undo);
	let state = document(&app, h).expect("open");
	assert!(state.text.is_some_and(|text| text == "original\n"));
	assert!(state.clean, "the replica is clean before the hub replies");
	assert!(!dirty_dot(&app), "Undo to disk clears the dirty marker");
	command(&mut app, EditCommand::Redo);
	assert!(dirty_dot(&app), "Redo restores unsaved text");
	command(&mut app, EditCommand::Undo);
	assert_eq!(guard::close(&mut app, guard::Target::Pane(block)), guard::Closing::Closed);
	assert!(app.session.pane(block).is_none());
	assert!(app.system.dialogs().next().is_none());
}

/// Closing an unsaved block again while it asks opens no second question;
/// another block has its own, though its file has the same name. Once
/// cancelled, closing asks again, and closing the tab instead takes over
/// the question: its answer closes the tab.
#[test]
fn closing_an_unsaved_block_again_keeps_its_one_question() {
	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, _) = window_on(&hub, dir.path());
	app.session.settings.confirm_close = crate::settings::ConfirmClose::Never;
	let mut blocks = Vec::new();
	for folder in ["a", "b"] {
		std::fs::create_dir(dir.path().join(folder)).expect("a folder");
		app.session.new_tab();
		let file = file_in(&dir.path().join(folder), "same.md", "text\n");
		let shown = open(&mut app, Open::new(file.clone(), Where::Beside)).expect("a file block");
		let h = open_document(&mut app, shown, &file, false);
		until(&mut app, "the load", |app| loaded(app, h));
		replace_document(&mut app, h, "edited\n");
		blocks.push((shown, app.session.tab().map(|t| t.id).expect("the new tab")));
	}
	let [(a, tab_a), (b, _)] = blocks[..] else {
		panic!("two blocks");
	};
	until(&mut app, "the edits", |app| loses_text(app, a) && loses_text(app, b));
	let dialogs = |app: &Tern| app.system.dialogs().collect::<Vec<_>>();
	let press = |app: &mut Tern, id, button| {
		stencil_window::system::answer_dialog(app, id, DialogResult::Message {
			button,
			checked: false,
		});
	};

	for _ in 0..3 {
		assert_eq!(guard::close(&mut app, guard::Target::Pane(a)), guard::Closing::Asking);
	}
	let [first] = dialogs(&app)[..] else {
		panic!("one question for three requests");
	};
	for _ in 0..2 {
		assert_eq!(guard::close(&mut app, guard::Target::Pane(b)), guard::Closing::Asking);
	}
	let [_, other] = dialogs(&app)[..] else {
		panic!("the other block asks on its own");
	};

	press(&mut app, first, 2);
	assert_eq!(dialogs(&app), [other], "Cancel answers the first alone");
	assert!(app.session.pane(a).is_some(), "Cancel keeps the block");

	assert_eq!(guard::close(&mut app, guard::Target::Pane(a)), guard::Closing::Asking);
	assert_eq!(guard::close(&mut app, guard::Target::Tab(tab_a)), guard::Closing::Asking);
	let [_, again] = dialogs(&app)[..] else {
		panic!("closing asks again, once for the block and its tab");
	};
	press(&mut app, again, 1);
	assert!(app.session.tabs.iter().all(|t| t.id != tab_a), "the tab closes");
	assert!(app.session.pane(b).is_some(), "the other block still waits");
	press(&mut app, other, 1);
	assert!(app.session.pane(b).is_none());
	assert!(app.files.asking.is_empty(), "nothing is asked any more");
}

/// The close question where Tern draws it: closing again leaves the one on
/// screen, Esc takes it away so that closing asks afresh, and ⏎ saves, on a
/// button that isn't red.
#[test]
fn a_drawn_close_question_opens_once_and_again_after_esc() {
	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, _) = window_on(&hub, dir.path());
	app.session.settings.confirm_close = crate::settings::ConfirmClose::Never;
	let file = file_in(dir.path(), "note.md", "text\n");
	let shown = open(&mut app, Open::new(file.clone(), Where::Beside)).expect("a file block");
	let h = open_document(&mut app, shown, &file, false);
	until(&mut app, "the load", |app| loaded(app, h));
	replace_document(&mut app, h, "edited\n");
	until(&mut app, "the edit", |app| loses_text(app, shown));
	let drawn = |app: &Tern| {
		let layers = app.ui.query_all(".mdl-layer").expect("selector");
		layers
			.into_iter()
			.filter(|&layer| !app.ui.is_exiting(layer))
			.count()
	};
	let press = |app: &mut Tern, key| {
		app.ui.handle_input(stencil_ui::InputEvent::KeyDown {
			key,
			mods: stencil_ui::Modifiers::default(),
			repeat: false,
			physical: Default::default(),
		});
		app.drain_deferred();
	};

	for key in [stencil_ui::Key::Escape, stencil_ui::Key::Enter] {
		assert_eq!(guard::close(&mut app, guard::Target::Pane(shown)), guard::Closing::Asking);
		let [question] = app.system.dialogs().collect::<Vec<_>>()[..] else {
			panic!("closing asks");
		};
		stencil_window::system::answer_dialog(&mut app, question, DialogResult::Unshown);
		app.render();
		for _ in 0..2 {
			assert_eq!(guard::close(&mut app, guard::Target::Pane(shown)), guard::Closing::Asking);
			app.render();
		}
		assert_eq!((drawn(&app), app.system.dialogs().count()), (1, 0), "one question");
		let save = app.ui.focused().expect("the default button");
		assert_eq!(app.ui.text_content(save), "Save");
		assert!(!app.ui.has_class(save, "bad"), "saving loses nothing");
		assert!(app.session.pane(shown).is_some());
		press(&mut app, key);
		assert_eq!(drawn(&app), 0);
	}
	until(&mut app, "the save and the close", |app| app.session.pane(shown).is_none());
	assert_eq!(std::fs::read_to_string(&file.path).expect("the file"), "edited\n");
	assert!(app.files.asking.is_empty(), "nothing is asked any more");
}

#[cfg(desktop)]
#[test]
fn the_last_panes_unsaved_file_keeps_the_window_open_until_saved() {
	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, _) = window_on(&hub, dir.path());
	app.session.settings.confirm_close = crate::settings::ConfirmClose::Never;
	app.session.close_tab(0);
	let file = file_in(dir.path(), "last.md", "original\n");
	let pane = open(&mut app, Open::new(file.clone(), Where::Tab)).expect("an editor");
	let h = open_document(&mut app, pane, &file, false);
	until(&mut app, "the editor load", |app| {
		loaded(app, h)
			&& app
				.files
				.doc_of_block(pane)
				.is_some_and(|d| d.load == Load::Ready)
	});
	replace_document(&mut app, h, "edited\n");

	for button in [2, 0] {
		guard::close_focused(&mut app);
		let [id] = app.system.dialogs().collect::<Vec<_>>()[..] else {
			panic!("one unsaved-file question");
		};
		assert!(app.session.pane(pane).is_some());
		assert!(!app.close_window);
		stencil_window::system::answer_dialog(&mut app, id, DialogResult::Message {
			button,
			checked: false,
		});
	}
	until(&mut app, "the window closing after save", |app| app.close_window);
	assert!(app.session.pane(pane).is_none());
	assert_eq!(std::fs::read_to_string(&file.path).expect("the file"), "edited\n");
}

/// Save in a block's close question writes a file that does not exist
/// yet before the block closes.
#[test]
fn saving_a_new_file_on_close_writes_it_before_the_block_closes() {
	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, _) = window_on(&hub, dir.path());
	let path = dir.path().canonicalize().expect("canonical").join("new.md");
	let file = FileRef::local(&path);
	let shown = open(&mut app, Open::new(file.clone(), Where::Beside)).expect("a file block");
	let h = open_document(&mut app, shown, &file, true);
	// The handle's load and the block's own document arrive apart.
	until(&mut app, "the load of a file not on disk yet", |app| {
		loaded(app, h) && app.files.doc_of_block(shown).is_some_and(|d| d.new_file)
	});
	replace_document(&mut app, h, "fresh\n");

	assert!(!close_pane(&mut app, shown), "unsaved text asks first");
	let [id] = app.system.dialogs().collect::<Vec<_>>()[..] else {
		panic!("one close question");
	};
	let save = DialogResult::Message { button: 0, checked: false };
	stencil_window::system::answer_dialog(&mut app, id, save);
	until(&mut app, "the block closing once written", |app| app.session.pane(shown).is_none());
	assert_eq!(std::fs::read_to_string(&path).expect("the new file"), "fresh\n");
}

/// A note's `note:` name has no extension to sniff: it stays Markdown,
/// rendered, once its text loads.
#[test]
fn a_new_note_shows_rendered_markdown_once_loaded() {
	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, _) = window_on(&hub(), dir.path());
	let note = app.session.new_note().expect("a note block");
	until(&mut app, "the note loading", |app| {
		app.files
			.doc_of_block(note)
			.is_some_and(|d| d.load == Load::Ready)
	});
	app.render();
	let shown = app
		.session
		.pane(note)
		.and_then(Pane::file)
		.map(|b| (b.kind, b.mode));
	assert_eq!(shown, Some((Kind::Markdown, Mode::Rendered)));
	let view = super::views::file_handle(&app, note)
		.and_then(|h| h.view(&app.ui))
		.expect("file view");
	assert_eq!(view.mode(), Mode::Rendered);
}

/// A note typed into while its hub was replaced by one whose file moved on
/// keeps the file's text, and the window's opens as a note of its own. A
/// file changed under unsaved text shows the bar, and Keep mine writes it.
#[test]
fn a_note_in_conflict_keeps_both_texts_and_saves_only_when_asked() {
	let dir = tempfile::tempdir().expect("tmp");
	let start = |name: &str| {
		let journals = dir.path().join(name).join("buffers");
		let notes = crate::files::hub::notes_dir(&journals);
		std::fs::create_dir_all(&notes).expect("the notes' folder");
		(Arc::new(crate::files::hub::Hub::start(Some(journals)).expect("hub")), notes)
	};
	let (old, _) = start("old");
	let (new, notes) = start("new");
	let (mut app, _) = window_on(&old, dir.path());
	let note = app.session.new_note().expect("a note block");
	app.render();
	let file = app
		.session
		.pane(note)
		.and_then(Pane::file)
		.map(|b| b.file.clone())
		.expect("the note's file");
	let h = open_document(&mut app, note, &file, true);
	until(&mut app, "the note loading", |app| loaded(app, h));
	let name = file.path.to_string_lossy().replace("note:", "");
	let on_disk = notes.join(format!("{name}.md"));
	std::fs::write(&on_disk, "theirs\n").expect("the file moved on");
	replace_document(&mut app, h, "mine\n");
	app.files.client.in_process(LOCAL, &new);
	let holds = |app: &Tern, block: u64, text: &str| {
		app.files
			.doc_of_block(block)
			.filter(|d| d.load == Load::Ready)
			.and_then(|d| d.text.as_ref())
			.is_some_and(|t| t.borrow().text.to_string() == text)
	};
	until(&mut app, "the window's text as a note of its own", |app| {
		app.session
			.panes
			.iter()
			.any(|p| p.id != note && holds(app, p.id, "mine\n"))
	});
	assert!(holds(&app, note, "theirs\n"));
	new.flush().expect("written");
	assert_eq!(std::fs::read_to_string(&on_disk).expect("the note"), "theirs\n");
	// Nothing can be saved until another program's file is there.
	std::fs::remove_file(&on_disk).expect("removed");
	std::fs::create_dir(&on_disk).expect("in the way");
	std::fs::write(on_disk.join("in-the-way"), "").expect("in the way");
	replace_document(&mut app, h, "mine\n");
	new.flush().expect("journaled");
	std::fs::remove_dir_all(&on_disk).expect("removed");
	std::fs::write(&on_disk, "outside\n").expect("another program's");
	new.flush().expect("journaled");
	until(&mut app, "the conflict bar", |app| {
		app.files
			.doc_of_handle(h)
			.is_some_and(|d| d.bar == Bar::Conflict)
	});
	assert_eq!(std::fs::read_to_string(&on_disk).expect("the note"), "outside\n");
	action(&mut app, note, FileAction::KeepMine);
	until(&mut app, "the save", |_| {
		std::fs::read_to_string(&on_disk).is_ok_and(|text| text == "mine\n")
	});
}

/// The hub let go of a buffer with a change on its way: only this window has
/// that text, and a note of its own keeps it.
#[test]
fn text_only_the_window_has_goes_on_as_a_note() {
	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, block) = window_on(&hub(), dir.path());
	let file = file_in(dir.path(), "a.txt", "text\n");
	let h = open_document(&mut app, block, &file, false);
	until(&mut app, "the load", |app| loaded(app, h));
	let doc = app.files.doc_of_handle(h).expect("open").id;
	replace_document(&mut app, h, "typed\n");
	let gone = FileEvent::Changed { doc, disk: None, kind: wire::DiskChange::Binary, clean: false };
	super::events::apply(&mut app, gone, 0.0);
	until(&mut app, "a note with the text", |app| {
		app.session.panes.iter().any(|p| {
			p.file().is_some_and(|b| b.is_note())
				&& app
					.files
					.doc_of_block(p.id)
					.filter(|d| d.load == Load::Ready)
					.and_then(|d| d.text.as_ref())
					.is_some_and(|t| t.borrow().text.to_string() == "typed\n")
		})
	});
}

/// Closing a session's note keeps its file: no Undo runs out on it, and
/// the note comes back with its saved text.
#[test]
fn a_closed_session_note_reopens_with_its_text() {
	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, block) = window_on(&hub, dir.path());
	let note = app.session.session_note().expect("the session's note");
	app.render();
	let file = app
		.session
		.pane(note)
		.and_then(Pane::file)
		.map(|b| b.file.clone())
		.expect("a note block");
	let h = open_document(&mut app, block, &file, false);
	until(&mut app, "the note loading", |app| loaded(app, h));
	replace_document(&mut app, h, "Saleh Test\n");
	save_document(&mut app, h, None, None, false);
	until(&mut app, "the save", |app| {
		matches!(document_save_state(app, h), SaveState::Saved { .. })
	});
	close_document(&mut app, h);

	assert!(close_pane(&mut app, note));
	assert!(app.session.pane(note).is_none());
	assert!(app.files.closing.is_empty(), "no Undo deletes it later");
	// Quitting deletes the closed notes whose Undo is still up.
	quit(&mut app);
	let again = app.session.session_note().expect("the note again");
	app.render();
	assert_eq!(
		app.session
			.pane(again)
			.and_then(Pane::file)
			.map(|b| &b.file),
		Some(&file)
	);
	let h = open_document(&mut app, block, &file, false);
	until(&mut app, "the note loading again", |app| loaded(app, h));
	assert_eq!(text_of(&app, h).as_deref(), Some("Saleh Test\n"));
}

/// An empty session note closed leaves no file behind, and its command
/// brings the same note back, empty.
#[test]
fn a_closed_empty_session_note_leaves_no_file() {
	let dir = tempfile::tempdir().expect("tmp");
	let journals = dir.path().join("buffers");
	let hub = Arc::new(crate::files::hub::Hub::start(Some(journals.clone())).expect("hub"));
	let (mut app, block) = window_on(&hub, dir.path());
	let note = app.session.session_note().expect("the session's note");
	app.render();
	let file = app
		.session
		.pane(note)
		.and_then(Pane::file)
		.map(|b| b.file.clone())
		.expect("a note block");
	let id = file
		.path
		.to_str()
		.and_then(|p| p.strip_prefix("note:"))
		.expect("a note id");
	let on_disk = crate::files::hub::notes_dir(&journals).join(format!("{id}.md"));
	let h = open_document(&mut app, block, &file, false);
	until(&mut app, "the note loading", |app| loaded(app, h));
	until(&mut app, "the note's file", |_| on_disk.exists());
	close_document(&mut app, h);

	assert!(close_pane(&mut app, note));
	until(&mut app, "the empty note's file going", |_| !on_disk.exists());
	let again = app.session.session_note().expect("the note again");
	app.render();
	assert_eq!(
		app.session
			.pane(again)
			.and_then(Pane::file)
			.map(|b| &b.file),
		Some(&file)
	);
	let h = open_document(&mut app, block, &file, false);
	until(&mut app, "the note loading again", |app| loaded(app, h));
	assert_eq!(text_of(&app, h).as_deref(), Some(""));
}

/// A Linux host's path a Windows client folded keeps `/`, so the host
/// opens that file rather than a new, empty one named with `\`.
#[test]
fn remote_paths_fold_with_slashes() {
	assert_eq!(fold_posix(r"/home/me/proj\src\main.rs"), "/home/me/proj/src/main.rs");
	assert_eq!(fold_posix(r"\home\me\proj\..\notes.md"), "/home/me/notes.md");
	assert_eq!(fold_posix("/home/me/./a/../../.."), "/");
	assert_eq!(fold_posix("~/src/../notes.md"), "~/notes.md");
	// Above the host's home: its hub expands `~` first.
	assert_eq!(fold_posix("~/../file"), "~/../file");
	assert_eq!(fold_posix(r"~\a\..\..\file"), "~/../file");
	assert_eq!(fold_posix("/~/../file"), "/file");
}

/// Runs what an edit made straight on a code view emitted, as the window does
/// after an input event.
fn deliver(app: &mut Tern) {
	app.ui.drain_work();
	app.drain_deferred();
}

struct Reply {
	text:  &'static str,
	calls: Arc<AtomicUsize>,
}

impl Reply {
	fn new(text: &'static str) -> Self {
		Self { text, calls: Arc::new(AtomicUsize::new(0)) }
	}

	fn counted(text: &'static str, calls: Arc<AtomicUsize>) -> Self {
		Self { text, calls }
	}
}

impl PredictProvider for Reply {
	fn name(&self) -> &str {
		"reply"
	}

	fn predict(
		&self,
		_req: &PredictRequest,
		cancel: &AtomicBool,
	) -> Result<Vec<String>, PredictError> {
		self.calls.fetch_add(1, Ordering::SeqCst);
		if cancel.load(Ordering::Relaxed) {
			return Err(PredictError::Cancelled);
		}
		Ok(vec![self.text.to_owned()])
	}
}

struct Blocking {
	started: flume::Sender<()>,
	release: flume::Receiver<()>,
}

impl Blocking {
	fn new() -> (Self, flume::Receiver<()>, flume::Sender<()>) {
		let (started, started_rx) = flume::unbounded();
		let (release_tx, release) = flume::unbounded();
		(Self { started, release }, started_rx, release_tx)
	}
}

impl PredictProvider for Blocking {
	fn name(&self) -> &str {
		"blocking"
	}

	fn predict(
		&self,
		_req: &PredictRequest,
		cancel: &AtomicBool,
	) -> Result<Vec<String>, PredictError> {
		let _ = self.started.send(());
		if self.release.recv_timeout(Duration::from_secs(5)).is_err() {
			return Err(PredictError::Http(String::from("release timed out")));
		}
		if cancel.load(Ordering::Relaxed) {
			return Err(PredictError::Cancelled);
		}
		Ok(vec![String::from(" + 1")])
	}
}

fn code_fixture(dir: &Path, name: &str, contents: &str) -> (Tern, u64, stencil_code::CodeHandle) {
	code_fixture_in_mode(dir, name, contents, None)
}

fn code_fixture_in_mode(
	dir: &Path,
	name: &str,
	contents: &str,
	mode: Option<Mode>,
) -> (Tern, u64, stencil_code::CodeHandle) {
	let hub = hub();
	let (mut app, _) = window_on(&hub, dir);
	app.session.settings.files.edit_predictions = true;
	let file = file_in(dir, name, contents);
	let id = open(&mut app, Open::new(file, Where::Beside)).expect("the block");
	until(&mut app, "loaded text", |app| text(app, id).as_deref() == Some(contents));
	if let Some(mode) = mode {
		app.session.set_file_mode(id, mode);
		app.render();
	}
	until(&mut app, "code view", |app| {
		super::views::code_handle(app, id)
			.and_then(|code| code.view(&app.ui))
			.is_some()
	});
	let code = super::views::code_handle(&app, id).expect("code view");
	code
		.with(&mut app.ui, |ui, view, doc| {
			view.focus(ui);
			view.set_caret(ui, doc, doc.text.len());
		})
		.expect("mounted code view");
	(app, id, code)
}

/// A pause in typing asks the configured provider for a prediction and shows
/// its ghost text; the selection change each edit emits for its own caret
/// must not cancel the debounce, while moving the caret still does.
#[test]
fn typing_pause_shows_ghost_text_until_the_caret_moves() {
	use stencil_ui::EditCommand;

	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, id, code) = code_fixture(dir.path(), "sum.rs", "let total = ");
	app.files
		.predict
		.set_provider(Some(Arc::new(Reply::new(" + 1"))));

	// Typing schedules a debounced prediction for the caret it leaves.
	code.type_text(&mut app.ui, "1");
	deliver(&mut app);
	assert_eq!(text(&app, id).as_deref(), Some("let total = 1"));
	assert!(code.view(&app.ui).is_some_and(|view| !view.has_ghost()));
	assert!(app.files.predict.has_pending());
	let typed_at = app.ui.now;
	app.ui.update(typed_at + DEBOUNCE_MS + 1.0);
	crate::view::stage::tick(&mut app);
	let deadline = Instant::now() + Duration::from_secs(5);
	loop {
		if code
			.view(&app.ui)
			.is_some_and(|view| view.ghost_text() == Some(" + 1"))
		{
			break;
		}
		assert!(Instant::now() < deadline, "no ghost text after the typing pause");
		crate::view::stage::tick(&mut app);
		thread::sleep(Duration::from_millis(5));
	}

	// A caret move before the pause elapses cancels the scheduled request.
	code.command(&mut app.ui, EditCommand::MoveLeft { extend: false });
	deliver(&mut app);
	assert!(code.view(&app.ui).is_some_and(|view| !view.has_ghost()));
	code.type_text(&mut app.ui, "2");
	deliver(&mut app);
	assert!(app.files.predict.has_pending());
	let typed_at = app.ui.now;
	code.command(&mut app.ui, EditCommand::MoveLeft { extend: false });
	deliver(&mut app);
	assert!(!app.files.predict.has_pending());
	app.ui.update(typed_at + DEBOUNCE_MS + 1.0);
	crate::view::stage::tick(&mut app);
	assert!(!app.files.predict.has_pending());
	assert!(code.view(&app.ui).is_some_and(|view| !view.has_ghost()));
}

/// An edit that keeps a ghost suggestion on screen (accepting one word or
/// typing through its prefix) leaves the rest of the suggestion alone instead
/// of asking the provider for a replacement once the pause elapses.
#[test]
fn ghost_preserving_edits_keep_the_suggestion_past_the_pause() {
	use stencil_ui::{EditCommand, InputEvent};

	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, id, code) = code_fixture(dir.path(), "sum.rs", "let total = ");
	app.files
		.predict
		.set_provider(Some(Arc::new(Reply::new("alpha beta"))));

	// Type, wait out the pause, and let the ghost suggestion land.
	code.type_text(&mut app.ui, "1");
	deliver(&mut app);
	let typed_at = app.ui.now;
	app.ui.update(typed_at + DEBOUNCE_MS + 1.0);
	crate::view::stage::tick(&mut app);
	let deadline = Instant::now() + Duration::from_secs(5);
	loop {
		if code
			.view(&app.ui)
			.is_some_and(|view| view.ghost_text() == Some("alpha beta"))
		{
			break;
		}
		assert!(Instant::now() < deadline, "no ghost text after the typing pause");
		crate::view::stage::tick(&mut app);
		thread::sleep(Duration::from_millis(5));
	}

	// Accepting one word keeps the remainder without scheduling a request.
	code.command(&mut app.ui, EditCommand::MoveWordRight { extend: false });
	deliver(&mut app);
	assert_eq!(text(&app, id).as_deref(), Some("let total = 1alpha"));
	assert_eq!(code.view(&app.ui).and_then(|view| view.ghost_text()), Some(" beta"));
	assert!(!app.files.predict.has_pending());
	let typed_at = app.ui.now;
	app.ui.update(typed_at + DEBOUNCE_MS + 1.0);
	crate::view::stage::tick(&mut app);
	assert_eq!(code.view(&app.ui).and_then(|view| view.ghost_text()), Some(" beta"));

	// Typing through the prefix keeps shrinking the same suggestion.
	app.ui.handle_input(InputEvent::Text(" ".into()));
	deliver(&mut app);
	assert_eq!(text(&app, id).as_deref(), Some("let total = 1alpha "));
	assert_eq!(code.view(&app.ui).and_then(|view| view.ghost_text()), Some("beta"));
	assert!(!app.files.predict.has_pending());
	let typed_at = app.ui.now;
	app.ui.update(typed_at + DEBOUNCE_MS + 1.0);
	crate::view::stage::tick(&mut app);
	assert_eq!(code.view(&app.ui).and_then(|view| view.ghost_text()), Some("beta"));
}

/// A window with a remote host whose files a daemon in this process serves,
/// and the host's shell pane, the focused one.
#[cfg(all(desktop, unix))]
fn window_on_a_host(dir: &Path) -> (Tern, u64) {
	use crate::daemon::client::Client;
	let socket = crate::daemon::private_socket(dir);
	let path = socket.clone();
	stencil_thread::Builder::new("tern-daemon", stencil_thread::Qos::User)
		.spawn(move || crate::daemon::serve(&path))
		.expect("spawn");
	let deadline = Instant::now() + Duration::from_secs(5);
	let (client, welcome) = loop {
		match Client::connect_to(&socket) {
			Ok(attached) => break attached,
			Err(error) => assert!(Instant::now() < deadline, "no daemon: {error}"),
		}
		thread::sleep(Duration::from_millis(5));
	};
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, dir.to_path_buf(), true));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	let host = app
		.session
		.attach_client("box", client, welcome)
		.expect("the host attaches");
	app.session.switch_host(host);
	super::bind::link_hosts(&mut app);
	app.render();
	let pane = app.session.focus_id().expect("the host's pane");
	assert_eq!(crate::session::hosts::host_of(pane), host);
	assert!(app.files.reaches(host));
	(app, pane)
}

/// Host `event` as the window hands it over: to the extensions, then the
/// document.
#[cfg(all(desktop, unix))]
fn send(app: &mut Tern, event: Event) {
	let event = <Tern as stencil_window::App>::extensions::<Tern>()
		.host_event(None, stencil_window::Lent::new(app), event)
		.expect_err("no extension keeps input");
	if let Some(input) = stencil_window::translate(event) {
		app.ui.handle_input(input);
	}
	app.drain_deferred();
}

#[cfg(all(desktop, unix))]
const NONE: Modifiers = Modifiers {
	shift:     false,
	secondary: false,
	alt:       false,
	primary:   false,
	alt_right: false,
};

/// The `clicks`-th primary mouse press in a row, at `pos`.
#[cfg(all(desktop, unix))]
const fn down(pos: Vec2, clicks: u32, mods: Modifiers) -> Event {
	Event::PointerDown { pos, button: PointerButton::Primary, clicks, pointer: Pointer::MOUSE, mods }
}

#[cfg(all(desktop, unix))]
const fn up(pos: Vec2, mods: Modifiers) -> Event {
	Event::PointerUp { pos, button: PointerButton::Primary, pointer: Pointer::MOUSE, mods }
}

#[cfg(all(desktop, unix))]
const fn moved(pos: Vec2, mods: Modifiers) -> Event {
	Event::PointerMove { pos, pressed: false, pointer: Pointer::MOUSE, mods }
}

#[cfg(all(desktop, unix))]
const fn key_down(key: Key) -> Event {
	Event::Key {
		key,
		code: stencil_ui::Code::Unidentified,
		unshifted: None,
		chars: String::new(),
		mods: NONE,
		repeat: false,
		down: true,
	}
}

#[cfg(all(desktop, unix))]
fn preedit(text: &str) -> Event {
	Event::Preedit { text: text.to_owned(), cursor: None }
}

/// The window's browser block and its page.
#[cfg(all(desktop, unix))]
fn browser_page(app: &Tern) -> (u64, stencil_ui::NodeId) {
	let mut panes = app.session.panes.iter();
	let block = panes
		.find(|p| p.page().is_some())
		.expect("the browser block")
		.id;
	let page = crate::view::browser::web(app, block).and_then(|web| web.page(&app.ui));
	(block, page.expect("its page"))
}

/// The host reports that `page` took the keyboard.
#[cfg(all(desktop, unix))]
fn page_focused(app: &mut Tern, page: stencil_ui::NodeId) {
	let focus = stencil_webview::WebEvent::Focus(true);
	assert!(stencil_webview::deliver(&mut app.ui, page, focus));
	app.drain_deferred();
}

/// A link to an HTML file on a remote host opens its page there, as one on
/// this machine does: written as a `file:` address or from the host's home,
/// and a second time in the same block. A link to a line opens the source.
#[cfg(all(desktop, unix))]
#[test]
fn a_link_to_a_remote_page_opens_in_a_browser_block_on_its_host() {
	use crate::session::hosts::host_of;

	let dir = tempfile::tempdir().expect("tmp");
	let dir = dir.path().canonicalize().expect("canonical");
	let path = dir.join("page.html");
	std::fs::write(&path, "<h1>hi</h1>").expect("fixture");
	let url = stencil_os::path::file_url(&path).expect("absolute");
	let (mut app, pane) = window_on_a_host(&dir);
	let follow = |app: &mut Tern, link: &str| {
		let origin = crate::view::LinkOrigin::InApp;
		crate::view::follow_link(app, pane, link, Modifiers::default(), true, origin);
		app.session.focus_id().expect("a block")
	};

	let page = follow(&mut app, &url);
	until(&mut app, "browser block", |app| app.session.browser_showing(&url) == Some(page));
	assert_eq!(host_of(page), host_of(pane));
	assert_eq!(follow(&mut app, &url), page, "the block already showing it");

	let source = follow(&mut app, &format!("{url}#L1"));
	until(&mut app, "source", |app| app.files.doc_of_block(source).is_some());
	assert!(app.session.pane(source).and_then(Pane::file).is_some());

	app.session.close_pane(page);
	let home = crate::session::home_dir().canonicalize().expect("a home");
	let up = "../".repeat(home.components().count() - 1);
	let rooted = path.strip_prefix("/").expect("rooted").display();
	let page = follow(&mut app, &format!("~/{up}{rooted}"));
	until(&mut app, "page under the home", |app| app.session.browser_showing(&url) == Some(page));
}

/// An HTML file opened over a pane, as the phone opens files, goes back to
/// that pane from its browser block.
#[test]
fn a_page_opened_over_a_pane_goes_back_to_it() {
	use crate::view::phone_nav;

	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, under) = window_on(&hub(), dir.path());
	assert!(phone_nav::crumbs(&app, under).is_empty());
	let file = file_in(dir.path(), "page.html", "<h1>hi</h1>");
	let page = open_from(&mut app, Open::new(file, Where::Over(under)), plugins::Origin::Link)
		.block()
		.expect("page");
	until(&mut app, "browser block", |app| {
		app.session.pane(page).is_some_and(|p| p.page().is_some())
	});
	assert_eq!(phone_nav::crumbs(&app, page).len(), 1);
	phone_nav::pop(&mut app, page, 1);
	assert!(app.session.pane(page).is_none());
	assert_eq!(app.session.focus_id(), Some(under));
}

/// Three fingers on the trackpad moving `dy` points, or lifting.
#[cfg(all(desktop, unix))]
fn fingers(app: &mut Tern, dy: f64, phase: ScrollPhase) {
	send(app, Event::FingerSwipe { pos: Vec2::new(640.0, 400.0), dx: 0.0, dy, phase });
}

/// Three fingers swiping down to the tab peek, not lifted yet.
#[cfg(all(desktop, unix))]
fn swiping(app: &mut Tern) {
	fingers(app, 0.0, ScrollPhase::Began);
	fingers(app, 300.0, ScrollPhase::Changed);
}

/// A discrete three-finger swipe `direction` over the window's page, whose
/// history goes back or not.
#[cfg(all(desktop, unix))]
fn swipe_page(app: &mut Tern, direction: SwipeDirection, back: bool) {
	let (_, page) = browser_page(app);
	let history = |app: &mut Tern, back| {
		let event = stencil_webview::WebEvent::History { back, forward: false };
		assert!(stencil_webview::deliver(&mut app.ui, page, event));
		app.drain_deferred();
	};
	history(app, back);
	let pos = app.ui.rect(page).raw().center();
	send(app, Event::Swipe { pos, direction });
	history(app, false);
}

/// Two fingers scrolling: a third touch is a palm, not a swipe.
#[cfg(all(desktop, unix))]
fn scrolled(app: &mut Tern) {
	for (dy, phase) in [(-10.0, ScrollPhase::Began), (0.0, ScrollPhase::Ended)] {
		send(app, Event::Scroll {
			pos: Vec2::new(640.0, 400.0),
			dx: 0.0,
			dy,
			precise: true,
			phase,
			momentum: ScrollPhase::None,
			mods: NONE,
		});
	}
}

/// ⌘-presses the path on `pane`'s top row, which waits for the host's answer;
/// where it is.
#[cfg(all(desktop, unix))]
fn press_path(app: &mut Tern, pane: u64, what: &str) -> Vec2 {
	const LINK: Modifiers = Modifiers { primary: true, ..NONE };
	app.session.focus(pane);
	app.render();
	// The frame that measures the grid's cells.
	stencil_window::Doc::tick(app, 16.0);
	stencil_window::update(app, 16.0);
	let cell = app
		.stage
		.grid(&app.ui, pane)
		.and_then(|grid| grid.cell_rect(&app.ui, 0, 1, 1))
		.expect("the first cell of the path");
	let at = Vec2::new(cell.x + 0.5, cell.center().y);
	send(app, down(at, 1, LINK));
	assert!(crate::view::termlinks::pending(app), "{what}: the click waits for the host");
	at
}

/// The block showing `file`.
#[cfg(all(desktop, unix))]
fn block_of(app: &Tern, file: &Path) -> Option<u64> {
	let mut panes = app.session.panes.iter();
	panes
		.find(|p| p.file().is_some_and(|f| f.file.path == file))
		.map(|p| p.id)
}

/// A ⌘-click on a path a remote host has not answered about yet opens nothing
/// once the user did something else.
#[cfg(all(desktop, unix))]
#[test]
fn a_waiting_path_click_ends_at_the_next_press_or_key() {
	const LINK: Modifiers = Modifiers { primary: true, ..NONE };
	const AWAY: Vec2 = Vec2::new(2.0, 2.0);
	/// What is done, with the path at the point, while the click waits.
	type Then = fn(&mut Tern, Vec2);
	/// How a swipe the answer came during ends.
	type End = fn(&mut Tern);
	let cases: [(&str, Then, bool); 26] = [
		("nothing", |_, _| {}, true),
		(
			"a double click",
			|app, at| {
				send(app, up(at, LINK));
				send(app, down(at, 2, LINK));
			},
			true,
		),
		(
			"a double click crossing the edge of the path",
			|app, at| {
				send(app, up(at, LINK));
				send(app, down(Vec2::new(at.x - 1.0, at.y), 2, LINK));
			},
			false,
		),
		(
			"a modifier key",
			|app, _| send(app, key_down(Key::Other(stencil_ui::Code::ShiftLeft))),
			true,
		),
		("a preedit that ends", |app, _| send(app, preedit("")), true),
		(
			"scrolling",
			|app, pos| {
				let phase = stencil_platform::ScrollPhase::default();
				let (dx, dy, precise, momentum, mods) = (0.0, -40.0, true, phase, NONE);
				send(app, Event::Scroll { pos, dx, dy, precise, phase, momentum, mods });
			},
			true,
		),
		("a plain double press", |app, at| send(app, down(at, 2, NONE)), false),
		("a link click elsewhere", |app, _| send(app, down(AWAY, 1, LINK)), false),
		("a key", |app, _| send(app, key_down(Key::Char('a'))), false),
		("Edit > Paste", |app, _| send(app, Event::Command(stencil_ui::EditCommand::Paste)), false),
		("text without a key", |app, _| send(app, Event::Text("a".into())), false),
		("a preedit", |app, _| send(app, preedit("に")), false),
		("a menu item", |app, _| send(app, Event::Menu(String::from("settings"))), false),
		(
			"a drop",
			|app, _| {
				let data = stencil_platform::DragData::default();
				send(app, Event::Drop { pos: AWAY, data, op: stencil_platform::DropOp::Copy });
			},
			false,
		),
		(
			"a clicked notification",
			|app, _| {
				use stencil_window::system::{HasSystem as _, SystemEvent};
				let id = String::from("another app's");
				app.system_event(&SystemEvent::NotificationClicked { id, action: None });
			},
			false,
		),
		(
			"a discrete swipe",
			|app, pos| {
				send(app, Event::Swipe { pos, direction: SwipeDirection::Down });
				crate::view::peek::show(app, crate::view::peek::Level::Closed);
			},
			false,
		),
		(
			"a discrete swipe with no peek to close",
			|app, pos| send(app, Event::Swipe { pos, direction: SwipeDirection::Up }),
			true,
		),
		(
			"a discrete swipe with no other tab",
			|app, pos| send(app, Event::Swipe { pos, direction: SwipeDirection::Left }),
			true,
		),
		(
			"a discrete swipe taking a page back",
			|app, _| swipe_page(app, SwipeDirection::Left, true),
			false,
		),
		(
			"a discrete swipe over a page with no history",
			|app, _| swipe_page(app, SwipeDirection::Left, false),
			true,
		),
		(
			"three fingers swiping",
			|app, _| {
				swiping(app);
				fingers(app, 0.0, ScrollPhase::Ended);
				crate::view::peek::show(app, crate::view::peek::Level::Closed);
			},
			false,
		),
		(
			"a palm moving before a scroll",
			|app, _| {
				swiping(app);
				scrolled(app);
				fingers(app, 0.0, ScrollPhase::Ended);
				crate::view::peek::show(app, crate::view::peek::Level::Closed);
			},
			true,
		),
		(
			"a swipe with nowhere to go",
			|app, _| {
				fingers(app, 0.0, ScrollPhase::Began);
				fingers(app, -300.0, ScrollPhase::Changed);
				fingers(app, 0.0, ScrollPhase::Ended);
			},
			true,
		),
		(
			"a press no element gets, on a scrollbar",
			|app, _| {
				let [list, rows] = [(); 2].map(|()| app.ui.create(stencil_ui::Tag::Div));
				app.ui.set_style(
					list,
					"position:fixed;right:0;bottom:0;width:100px;height:100px;z-index:9999;overflow-y:\
					 auto",
				);
				app.ui.set_style(rows, "height:1000px");
				app.ui.append(list, rows);
				let body = app.ui.body();
				app.ui.append(body, list);
				let bar = Vec2::new(1276.0, 750.0);
				send(app, down(bar, 1, NONE));
				assert_eq!(app.ui.input().bar(), Some(list), "the press holds the scrollbar");
				send(app, up(bar, NONE));
				app.ui.remove(list);
			},
			false,
		),
		// The page's native view takes the press; its focus is all the app hears.
		(
			"a press in a web page",
			|app, _| {
				let (block, page) = browser_page(app);
				assert_ne!(app.session.focus_id(), Some(block), "the terminal has focus");
				page_focused(app, page);
				assert_eq!(app.session.focus_id(), Some(block), "the page's block has focus");
			},
			false,
		),
		// The page reports the focus Tern gives it the same way.
		(
			"a web page Tern focused, following the pointer",
			|app, at| {
				use stencil_webview::WebDocument as _;
				app.session.settings.focus_follows_mouse = true;
				app.session.window_focused = true;
				let (block, page) = browser_page(app);
				let root = app.stage.pane_root(block).expect("the block's pane");
				let over = app.ui.rect(root).raw().center();
				send(app, up(at, NONE));
				send(app, moved(over, NONE));
				assert_eq!(app.session.focus_id(), Some(block), "focus follows the pointer");
				crate::view::browser::sync(app);
				assert!(app.ui.web_slot(page).expect("its web view").focused, "Tern asked");
				page_focused(app, page);
				app.session.settings.focus_follows_mouse = false;
			},
			true,
		),
	];
	let dir = tempfile::tempdir().expect("tmp");
	let dir = dir.path().canonicalize().expect("canonical");
	let file = dir.join("a.txt");
	std::fs::write(&file, "a").expect("fixture");
	let (mut app, pane) = window_on_a_host(&dir);
	app.stage.reclaim_terms(&mut app.session);
	let mut screen = stencil_term::Screen::new(200, 24);
	screen.feed(b" ");
	screen.feed(file.display().to_string().as_bytes());
	app.session.pane_mut(pane).expect("the pane").term = Some(stencil_term::Terminal::remote(
		screen,
		crate::session::tests::Played,
		&stencil_term::Inbox::new(),
	));
	app.session
		.new_browser("https://example.com/", Where::Beside);
	let mut wrong = Vec::new();
	for (what, then, opens) in cases {
		let at = press_path(&mut app, pane, what);
		then(&mut app, at);
		// Over the path again, whose answer is still to come.
		send(&mut app, up(at, LINK));
		send(&mut app, moved(at, LINK));
		assert!(crate::view::termlinks::pending(&app), "{what}: the host has not answered");
		until(&mut app, "the host's answer", |app| !crate::view::termlinks::pending(app));
		let opened = block_of(&app, &file);
		if opened.is_some() != opens {
			wrong.push(what);
		}
		// The next case starts over: the file closed, no composition, and the
		// link modifier up, so its click asks the host again.
		if let Some(block) = opened {
			app.session.close_pane(block);
		}
		send(&mut app, preedit(""));
		send(&mut app, moved(at, NONE));
	}
	assert!(wrong.is_empty(), "opened, or did not, against the rule: {wrong:?}");

	// The answer comes during a swipe, whose end decides.
	let ends: [(&str, End, bool); 4] = [
		("lifted", |app| fingers(app, 0.0, ScrollPhase::Ended), false),
		("a palm after all", scrolled, true),
		("the window losing the focus", |app| send(app, Event::WindowFocus(false)), true),
		(
			"a palm too late",
			|app| {
				let late = app.ui.now + 2000.0;
				stencil_window::Doc::tick(app, late);
				stencil_window::update(app, late);
				scrolled(app);
			},
			false,
		),
	];
	for (what, end, opens) in ends {
		let at = press_path(&mut app, pane, what);
		send(&mut app, up(at, LINK));
		swiping(&mut app);
		until(&mut app, "the host's answer", |app| !crate::view::termlinks::pending(app));
		assert_eq!(block_of(&app, &file), None, "{what}: opened during the swipe");
		end(&mut app);
		let opened = block_of(&app, &file);
		assert_eq!(opened.is_some(), opens, "{what}");
		if let Some(block) = opened {
			app.session.close_pane(block);
		}
		fingers(&mut app, 0.0, ScrollPhase::Ended);
		crate::view::peek::show(&mut app, crate::view::peek::Level::Closed);
		send(&mut app, moved(at, NONE));
	}

	// With another tab to go to, a discrete swipe sideways does something.
	let tab = app.session.nav.active;
	app.session.new_tab();
	let other = app.session.nav.active;
	app.session.select_tab(tab);
	let what = "a discrete swipe to another tab";
	let pos = press_path(&mut app, pane, what);
	send(&mut app, up(pos, LINK));
	send(&mut app, Event::Swipe { pos, direction: SwipeDirection::Left });
	assert_eq!(app.session.nav.active, other, "{what}: it shows");
	until(&mut app, "the host's answer", |app| !crate::view::termlinks::pending(app));
	assert_eq!(block_of(&app, &file), None, "{what}");
}

/// Losing focus cancels a pending prediction, and a window that lost focus does
/// not dispatch one when its pause elapses.
#[test]
fn focus_loss_cancels_pending_prediction() {
	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, _id, code) = code_fixture(dir.path(), "sum.rs", "let total = ");
	let calls = Arc::new(AtomicUsize::new(0));
	app.files
		.predict
		.set_provider(Some(Arc::new(Reply::counted(" + 1", Arc::clone(&calls)))));

	// Blurring the view cancels its pending debounce.
	code.type_text(&mut app.ui, "1");
	deliver(&mut app);
	assert!(app.files.predict.has_pending());
	code
		.with_view(&mut app.ui, |ui, _| ui.emit(code.root(), CodeAction::LspBlur))
		.expect("mounted code view");
	deliver(&mut app);
	assert!(!app.files.predict.has_pending());
	assert_eq!(calls.load(Ordering::SeqCst), 0, "blur never dispatched a request");

	// An inactive window does not dispatch the pending request.
	code.type_text(&mut app.ui, "2");
	deliver(&mut app);
	assert!(app.files.predict.has_pending());
	let typed_at = app.ui.now;
	app.session.set_window_focused(false);
	app.ui.update(typed_at + DEBOUNCE_MS + 1.0);
	crate::view::stage::tick(&mut app);
	assert!(!app.files.predict.has_pending());
	thread::sleep(Duration::from_millis(50));
	crate::view::stage::tick(&mut app);
	assert_eq!(calls.load(Ordering::SeqCst), 0, "inactive window dispatched no request");
	assert!(code.view(&app.ui).is_some_and(|view| !view.has_ghost()));
}

/// Synced selection echoes (edit echo / deferred reveal) keep the pending
/// prediction; a real selection change cancels it.
#[test]
fn synced_selection_keeps_prediction_but_selection_change_cancels() {
	let dir = tempfile::tempdir().expect("tmp");
	let hub = hub();
	let (mut app, other) = window_on(&hub, dir.path());
	app.session.settings.files.edit_predictions = true;
	let file = file_in(dir.path(), "sum.rs", "let total = ");
	let id = open(&mut app, Open::new(file, Where::Beside)).expect("the block");
	until(&mut app, "loaded text", |app| text(app, id).as_deref() == Some("let total = "));
	until(&mut app, "code view", |app| {
		super::views::code_handle(app, id)
			.and_then(|code| code.view(&app.ui))
			.is_some()
	});
	let code = super::views::code_handle(&app, id).expect("code view");
	code
		.with(&mut app.ui, |ui, view, doc| {
			view.focus(ui);
			view.set_caret(ui, doc, doc.text.len());
		})
		.expect("mounted code view");

	code.type_text(&mut app.ui, "1");
	deliver(&mut app);
	assert!(app.files.predict.has_pending(), "the edit's own echo kept the debounce");
	super::predict::on_selection_changed(&mut app, other);
	super::predict::on_blur(&mut app, other);
	assert!(app.files.predict.has_pending(), "another block's selection or blur does not cancel it");
	code
		.with_view(&mut app.ui, |ui, _| ui.emit(code.root(), CodeAction::SelectionSynced))
		.expect("mounted code view");
	deliver(&mut app);
	assert!(app.files.predict.has_pending(), "a synced echo keeps the prediction");
	code
		.with_view(&mut app.ui, |ui, _| ui.emit(code.root(), CodeAction::SelectionChanged))
		.expect("mounted code view");
	deliver(&mut app);
	assert!(!app.files.predict.has_pending(), "a real selection change cancels it");
}

/// Inserting a snippet starts an active tabstop session; predictions are not
/// scheduled or applied inside it.
#[test]
fn snippet_sessions_do_not_schedule_predictions() {
	use stencil_ui::{InputEvent, Key, Modifiers};

	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, id, code) = code_fixture(dir.path(), "sum.rs", "let total = ");
	app.files
		.predict
		.set_provider(Some(Arc::new(Reply::new(" + 1"))));

	super::actions::insert_snippet(&mut app, id, "let x = $1; let y = $2;");
	deliver(&mut app);
	assert!(code.view(&app.ui).is_some_and(CodeView::snippet_active));
	assert!(!app.files.predict.has_pending());

	// Even if ghost text is present, Tab steps the snippet instead of
	// accepting it.
	code
		.with(&mut app.ui, |ui, view, doc| {
			view.set_ghost_candidates(ui, &doc, vec![String::from("GHOST")]);
		})
		.expect("mounted code view");
	assert!(code.view(&app.ui).is_some_and(CodeView::has_ghost));
	let before = code
		.view(&app.ui)
		.expect("code view")
		.selections()
		.primary()
		.head;
	app.ui.handle_input(InputEvent::KeyDown {
		key:      Key::Tab,
		mods:     Modifiers::default(),
		repeat:   false,
		physical: Default::default(),
	});
	deliver(&mut app);
	assert!(!text(&app, id).is_some_and(|text| text.contains("GHOST")));
	assert!(code.view(&app.ui).is_some_and(CodeView::snippet_active));
	let after = code
		.view(&app.ui)
		.expect("code view")
		.selections()
		.primary()
		.head;
	assert_ne!(before, after, "Tab advanced the snippet tabstop");

	// Ghost-only keys also stay off while the snippet is active.
	app.ui.handle_input(InputEvent::KeyDown {
		key:      Key::Right,
		mods:     Modifiers { alt: true, ..Modifiers::default() },
		repeat:   false,
		physical: Default::default(),
	});
	deliver(&mut app);
	assert!(!text(&app, id).is_some_and(|text| text.contains("GHOST")));
	assert!(code.view(&app.ui).is_some_and(CodeView::snippet_active));

	let typed_at = app.ui.now;
	app.ui.update(typed_at + DEBOUNCE_MS + 1.0);
	crate::view::stage::tick(&mut app);
	assert!(code.view(&app.ui).is_some_and(|view| !view.has_ghost()));
}

/// IME composition cancels a pending prediction and keeps predictions out
/// while it is active.
#[test]
fn preedit_cancels_and_blocks_predictions() {
	use stencil_ui::InputEvent;

	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, id, code) = code_fixture(dir.path(), "sum.rs", "let total = ");
	app.files
		.predict
		.set_provider(Some(Arc::new(Reply::new(" + 1"))));

	code.type_text(&mut app.ui, "1");
	deliver(&mut app);
	assert!(app.files.predict.has_pending());

	app.ui
		.handle_input(InputEvent::Preedit { text: "ni".into(), cursor: None });
	deliver(&mut app);
	assert!(code.view(&app.ui).is_some_and(CodeView::has_preedit));
	assert!(!app.files.predict.has_pending());

	let typed_at = app.ui.now;
	app.ui.update(typed_at + DEBOUNCE_MS + 1.0);
	crate::view::stage::tick(&mut app);
	assert!(code.view(&app.ui).is_some_and(|view| !view.has_ghost()));

	// An edit while composing does not schedule a new request either.
	super::predict::on_edited(&mut app, id);
	deliver(&mut app);
	assert!(!app.files.predict.has_pending());

	// Clearing the composition repaints and lets predictions resume.
	app.ui
		.handle_input(InputEvent::Preedit { text: String::new(), cursor: None });
	deliver(&mut app);
	assert!(code.view(&app.ui).is_some_and(|view| !view.has_preedit()));

	// Losing focus clears the composition so predictions can resume later.
	app.ui
		.handle_input(InputEvent::Preedit { text: "ni".into(), cursor: None });
	deliver(&mut app);
	assert!(code.view(&app.ui).is_some_and(CodeView::has_preedit));
	app.ui.blur();
	app.ui.dispatch_pending();
	deliver(&mut app);
	assert!(code.view(&app.ui).is_some_and(|view| !view.has_preedit()));
}

/// Losing window focus clears ghost text but leaves an active composition to
/// the input method, like text fields.
#[test]
fn window_blur_keeps_preedit_and_clears_ghost() {
	use stencil_ui::InputEvent;

	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, _id, code) = code_fixture(dir.path(), "sum.rs", "let total = ");
	app.ui
		.handle_input(InputEvent::Preedit { text: "ni".into(), cursor: None });
	deliver(&mut app);
	assert!(code.view(&app.ui).is_some_and(CodeView::has_preedit));
	code
		.with(&mut app.ui, |ui, view, doc| {
			view.set_ghost_candidates(ui, &doc, vec![String::from("GHOST")]);
		})
		.expect("mounted code view");
	assert!(code.view(&app.ui).is_some_and(CodeView::has_ghost));

	app.session.set_window_focused(false);
	super::predict::on_window_blur(&mut app);
	assert!(code.view(&app.ui).is_some_and(CodeView::has_preedit));
	assert!(code.view(&app.ui).is_some_and(|view| !view.has_ghost()));
}

/// The Command Palette command triggers a prediction even after closing the
/// palette cleared widget focus.
#[test]
fn trigger_now_works_without_widget_focus() {
	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, _id, code) = code_fixture(dir.path(), "sum.rs", "let total = ");
	app.files
		.predict
		.set_provider(Some(Arc::new(Reply::new(" + 1"))));

	app.ui.blur();
	assert!(
		code
			.view(&app.ui)
			.is_some_and(|view| !view.focused(&app.ui))
	);
	super::predict::trigger_now(&mut app);
	let deadline = Instant::now() + Duration::from_secs(5);
	loop {
		crate::view::stage::tick(&mut app);
		if code
			.view(&app.ui)
			.is_some_and(|view| view.ghost_text() == Some(" + 1"))
		{
			break;
		}
		assert!(Instant::now() < deadline, "the command's ghost text did not land");
		thread::sleep(Duration::from_millis(5));
	}
}

/// Ghost keys run before host `keeps`, so PC Alt+→ accepts a word instead of
/// being swallowed by Tern's NavigateForward binding.
#[test]
fn ghost_keys_win_over_host_keeps() {
	use std::rc::Rc;

	use stencil_code::CodePolicy;
	use stencil_ui::{InputEvent, Key, Modifiers};

	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, id, code) = code_fixture(dir.path(), "sum.rs", "let total = ");
	app.files
		.predict
		.set_provider(Some(Arc::new(Reply::new("alpha beta"))));

	code.type_text(&mut app.ui, "1");
	deliver(&mut app);
	let typed_at = app.ui.now;
	app.ui.update(typed_at + DEBOUNCE_MS + 1.0);
	crate::view::stage::tick(&mut app);
	let deadline = Instant::now() + Duration::from_secs(5);
	loop {
		if code
			.view(&app.ui)
			.is_some_and(|view| view.ghost_text() == Some("alpha beta"))
		{
			break;
		}
		assert!(Instant::now() < deadline, "no ghost text after the typing pause");
		crate::view::stage::tick(&mut app);
		thread::sleep(Duration::from_millis(5));
	}

	app.ui.provide(code.root(), CodePolicy {
		keeps: Some(Rc::new(|_, _, _| true)),
		..CodePolicy::default()
	});
	app.ui.handle_input(InputEvent::KeyDown {
		key:      Key::Right,
		mods:     Modifiers { alt: true, ..Modifiers::default() },
		repeat:   false,
		physical: Default::default(),
	});
	deliver(&mut app);
	assert_eq!(text(&app, id).as_deref(), Some("let total = 1alpha"));
	assert_eq!(code.view(&app.ui).and_then(|view| view.ghost_text()), Some(" beta"));
}

/// IME composition cancels an in-flight prediction as well as a pending one.
#[test]
fn preedit_cancels_in_flight_prediction() {
	use stencil_ui::InputEvent;

	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, _id, code) = code_fixture(dir.path(), "sum.rs", "let total = ");
	let (blocking, started_rx, release_tx) = Blocking::new();
	app.files.predict.set_provider(Some(Arc::new(blocking)));

	code.type_text(&mut app.ui, "1");
	deliver(&mut app);
	let typed_at = app.ui.now;
	app.ui.update(typed_at + DEBOUNCE_MS + 1.0);
	crate::view::stage::tick(&mut app);
	started_rx
		.recv_timeout(Duration::from_secs(5))
		.expect("worker started");
	assert!(app.files.predict.has_active());

	app.ui
		.handle_input(InputEvent::Preedit { text: "ni".into(), cursor: None });
	deliver(&mut app);
	assert!(!app.files.predict.has_active());
	assert!(!app.files.predict.has_pending());

	release_tx.send(()).expect("release worker");
	let deadline = Instant::now() + Duration::from_secs(5);
	while !app.files.predict.has_queued() {
		assert!(Instant::now() < deadline, "worker outcome did not arrive");
		thread::sleep(Duration::from_millis(2));
	}
	crate::view::stage::tick(&mut app);
	assert!(!app.files.predict.has_queued());
	assert!(code.view(&app.ui).is_some_and(|view| !view.has_ghost()));
}

/// The phone key strip (`type_text`) preserves a ghost suggestion across
/// matching prefix typing just like keyboard input does.
#[test]
fn phone_typing_through_ghost_keeps_the_suggestion() {
	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, id, code) = code_fixture(dir.path(), "sum.rs", "let total = ");
	app.files
		.predict
		.set_provider(Some(Arc::new(Reply::new("alpha beta"))));

	code.type_text(&mut app.ui, "1");
	deliver(&mut app);
	let typed_at = app.ui.now;
	app.ui.update(typed_at + DEBOUNCE_MS + 1.0);
	crate::view::stage::tick(&mut app);
	let deadline = Instant::now() + Duration::from_secs(5);
	loop {
		if code
			.view(&app.ui)
			.is_some_and(|view| view.ghost_text() == Some("alpha beta"))
		{
			break;
		}
		assert!(Instant::now() < deadline, "no ghost text after the typing pause");
		crate::view::stage::tick(&mut app);
		thread::sleep(Duration::from_millis(5));
	}

	code.type_text(&mut app.ui, "alpha");
	deliver(&mut app);
	assert_eq!(text(&app, id).as_deref(), Some("let total = 1alpha"));
	assert_eq!(code.view(&app.ui).and_then(|view| view.ghost_text()), Some(" beta"));
	assert!(!app.files.predict.has_pending());
	let typed_at = app.ui.now;
	app.ui.update(typed_at + DEBOUNCE_MS + 1.0);
	crate::view::stage::tick(&mut app);
	assert_eq!(code.view(&app.ui).and_then(|view| view.ghost_text()), Some(" beta"));
}

/// A phone key-strip tap commits an active IME composition before inserting
/// the tapped key.
#[test]
fn phone_key_strip_commits_preedit_before_typing() {
	use stencil_ui::InputEvent;

	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, id, code) = code_fixture(dir.path(), "sum.rs", "let total = ");
	app.ui
		.handle_input(InputEvent::Preedit { text: "ni".into(), cursor: None });
	deliver(&mut app);
	assert!(code.view(&app.ui).is_some_and(CodeView::has_preedit));

	code.type_text(&mut app.ui, "x");
	deliver(&mut app);
	assert_eq!(text(&app, id).as_deref(), Some("let total = nix"));
	assert!(!code.view(&app.ui).is_some_and(CodeView::has_preedit));
}

/// Direct selection changes (Select All, Go to Line) drop ghost text and
/// cancel pending predictions.
#[test]
fn direct_caret_jumps_drop_ghost_and_cancel_pending_prediction() {
	use stencil_ui::EditCommand;

	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, id, code) = code_fixture(dir.path(), "sum.rs", "let total = \nlet other = 1\n");
	code
		.with(&mut app.ui, |ui, view, doc| {
			view.set_caret(ui, doc, 12);
			view.set_ghost_candidates(ui, doc, vec![String::from(" + 1")]);
		})
		.expect("mounted code view");
	assert!(code.view(&app.ui).is_some_and(CodeView::has_ghost));

	code.command(&mut app.ui, EditCommand::SelectAll);
	assert!(!code.view(&app.ui).is_some_and(CodeView::has_ghost));
	assert!(
		code
			.view(&app.ui)
			.is_some_and(|view| !view.selections().primary().is_empty())
	);

	code
		.with(&mut app.ui, |ui, view, doc| {
			view.set_caret(ui, doc, 12);
			view.set_ghost_candidates(ui, doc, vec![String::from(" + 1")]);
		})
		.expect("mounted code view");
	assert!(code.view(&app.ui).is_some_and(CodeView::has_ghost));
	super::opening::goto(&mut app, id, 2, 0);
	assert!(!code.view(&app.ui).is_some_and(CodeView::has_ghost));

	// A pending debounce is cancelled by a direct caret jump too.
	code.type_text(&mut app.ui, "2");
	deliver(&mut app);
	assert!(app.files.predict.has_pending());
	super::opening::goto(&mut app, id, 1, 0);
	assert!(!app.files.predict.has_pending());
}

/// Changing prediction settings cancels pending work, clears ghosts and drops
/// recent cross-file context.
#[test]
fn prediction_settings_changes_cancel_and_clear_state() {
	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, _id, code) = code_fixture(dir.path(), "sum.rs", "let total = ");

	code.type_text(&mut app.ui, "1");
	deliver(&mut app);
	assert!(app.files.predict.has_pending());
	assert!(!app.files.predict.recent_edits().is_empty());
	code
		.with(&mut app.ui, |ui, view, doc| {
			view.set_ghost_candidates(ui, doc, vec![String::from(" + 1")]);
		})
		.expect("mounted code view");
	assert!(code.view(&app.ui).is_some_and(CodeView::has_ghost));

	app.session.settings.files.edit_predictions = false;
	super::predict::settings_changed(&mut app);
	assert!(!app.files.predict.has_pending());
	assert!(app.files.predict.recent_edits().is_empty());
	assert!(!code.view(&app.ui).is_some_and(CodeView::has_ghost));
}

/// Recent-edit snippets are not recorded while predictions are disabled and
/// are dropped when their file closes.
#[test]
fn recent_edits_follow_open_prediction_files() {
	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, id, code) = code_fixture(dir.path(), "sum.rs", "let total = ");

	code.type_text(&mut app.ui, "1");
	deliver(&mut app);
	assert!(!app.files.predict.recent_edits().is_empty());

	app.session.settings.files.edit_predictions = false;
	super::predict::settings_changed(&mut app);
	assert!(app.files.predict.recent_edits().is_empty());
	code.type_text(&mut app.ui, "2");
	deliver(&mut app);
	assert!(app.files.predict.recent_edits().is_empty());

	app.session.settings.files.edit_predictions = true;
	code.type_text(&mut app.ui, "3");
	deliver(&mut app);
	assert!(!app.files.predict.recent_edits().is_empty());
	super::close::close_now(&mut app, id);
	assert!(app.files.predict.recent_edits().is_empty());
}

/// Rendered Markdown does not expose prediction commands through its hidden
/// source code view.
#[test]
fn rendered_markdown_does_not_trigger_prediction() {
	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, id, code) =
		code_fixture_in_mode(dir.path(), "note.md", "# Title\n\nbody\n", Some(Mode::Source));
	app.session.set_file_mode(id, Mode::Rendered);
	app.render();
	crate::view::stage::focus_grid(&mut app);
	app.session.set_window_focused(true);

	assert!(!super::inline_ai::available(&app));
	assert!(
		code
			.view(&app.ui)
			.is_some_and(|view| !view.focused(&app.ui))
	);
	super::predict::trigger_now(&mut app);
	assert!(!app.files.predict.has_pending());
	assert!(!app.files.predict.has_active());
	assert!(!app.files.predict.has_queued());
	assert!(
		code
			.view(&app.ui)
			.is_some_and(|view| !view.focused(&app.ui)),
		"triggering must not focus the hidden source view"
	);
	super::predict::on_edited(&mut app, id);
	assert!(!app.files.predict.has_pending());
	assert!(app.files.predict.recent_edits().is_empty());
}

/// An in-flight prediction is discarded when the block switches from Source
/// to Rendered before the worker finishes.
#[test]
fn in_flight_prediction_is_dropped_after_switching_to_rendered() {
	let dir = tempfile::tempdir().expect("tmp");
	let (mut app, id, code) =
		code_fixture_in_mode(dir.path(), "note.md", "# Title\n\nbody\n", Some(Mode::Source));
	let (blocking, started_rx, release_tx) = Blocking::new();
	app.files.predict.set_provider(Some(Arc::new(blocking)));
	code.type_text(&mut app.ui, "x");
	deliver(&mut app);
	let typed_at = app.ui.now;
	app.ui.update(typed_at + DEBOUNCE_MS + 1.0);
	crate::view::stage::tick(&mut app);
	started_rx
		.recv_timeout(Duration::from_secs(5))
		.expect("worker started");
	assert!(app.files.predict.has_active());

	app.session.set_file_mode(id, Mode::Rendered);
	app.render();
	release_tx.send(()).expect("release worker");
	let deadline = Instant::now() + Duration::from_secs(5);
	while !app.files.predict.has_queued() {
		assert!(Instant::now() < deadline, "worker outcome did not arrive");
		thread::sleep(Duration::from_millis(2));
	}
	crate::view::stage::tick(&mut app);
	assert!(!app.files.predict.has_queued());
	assert!(code.view(&app.ui).is_some_and(|view| !view.has_ghost()));
}
