//! The navigator against a backend whose answers arrive when a test says so.

use std::collections::HashSet;

use stencil_disasm::{
	DisasmError, DisasmEvent, DisasmOp, FunctionLink, StaticSnapshot,
	supervisor::{DisasmPeer, DisasmSession},
};
use stencil_ui::{InputEvent, Key, Modifiers, NodeId, Pointer, PointerButton, ScrollBehavior};
use tern::{
	session::{
		Session,
		disasm::{SideTab, StageSurface},
	},
	settings::Settings,
	view::{
		Tern,
		disasm::{
			self, BackendPhase, DisasmView, menus, pages, sidebar,
			world::{self, Database, FIRST_EA, FUNCTIONS, STRIDE},
		},
	},
};

struct Bench {
	app:      Tern,
	id:       u64,
	peer:     DisasmPeer,
	database: Database,
	now:      f64,
}

impl Bench {
	fn new(folders: bool) -> Self {
		Self::over(Database::new(FUNCTIONS, folders))
	}

	fn over(database: Database) -> Self {
		let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		let (id, peer) = world::open(&mut app);
		peer.send(database.opened());
		let mut bench = Self { app, id, peer, database, now: 0.0 };
		bench.settle();
		bench
	}

	/// Takes in what the backend sent, and draws.
	fn draw(&mut self) {
		disasm::poll(&mut self.app);
		// Laying out can scroll a list, which asks for more in the next frame.
		for _ in 0..2 {
			self.now += 100.0;
			stencil_window::update(&mut self.app, self.now);
		}
		self.app.render();
	}

	/// What the block asked for and has no answer to yet.
	fn asked(&mut self) -> Vec<(u64, DisasmOp)> {
		self.draw();
		std::iter::from_fn(|| self.peer.try_recv()).collect()
	}

	/// Answers one operation and draws; no two rows ever share a key.
	fn answer(&mut self, (ticket, op): &(u64, DisasmOp)) {
		self.peer.send(self.database.reply(*ticket, op));
		self.draw();
		let rows = sidebar::rows(&self.app.ui, self.sidebar());
		let distinct: HashSet<u64> = rows.iter().map(|(key, _)| *key).collect();
		assert_eq!(distinct.len(), rows.len(), "a row shows twice after {op:?}");
	}

	/// Fails one operation and draws.
	fn fail(&mut self, (ticket, _): &(u64, DisasmOp)) {
		let result = Err(DisasmError::Worker("refused".into()));
		self
			.peer
			.send(DisasmEvent::Reply { ticket: *ticket, result, dirty: false });
		self.draw();
	}

	/// Answers everything asked for, in order, until nothing is.
	fn settle(&mut self) {
		loop {
			let asked = self.asked();
			if asked.is_empty() {
				return;
			}
			for op in &asked {
				self.answer(op);
			}
		}
	}

	fn view(&self) -> &DisasmView {
		world::view(&self.app, self.id).unwrap()
	}

	fn sidebar(&self) -> NodeId {
		self.view().sidebar.root.unwrap()
	}

	/// Addresses of the functions loaded for an open folder.
	fn held(&self, folder: &str) -> Vec<u64> {
		let list = &self.view().sidebar.open_folders[folder];
		list.items.iter().map(|f| f.ea).collect()
	}

	/// Clicks the middle of `node`.
	fn click(&mut self, node: NodeId, button: PointerButton) {
		let rect = self.app.ui.rect(node).raw();
		let (x, y) = (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0);
		let (pointer, mods) = (Pointer::MOUSE, Modifiers::default());
		let ui = &mut self.app.ui;
		ui.handle_input(InputEvent::PointerMove { x, y, pointer, mods });
		ui.handle_input(InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		ui.handle_input(InputEvent::PointerUp { x, y, button, pointer, mods });
		self.draw();
	}

	/// Clicks the item of an open menu that `label` names.
	fn choose(&mut self, label: &str) {
		let ui = &self.app.ui;
		let item = ui
			.query_all("[role^=menuitem]")
			.unwrap()
			.into_iter()
			.find(|item| ui.text_content(*item).starts_with(label))
			.unwrap_or_else(|| panic!("no menu item {label}"));
		self.click(item, PointerButton::Primary);
	}

	/// The row on screen labelled `label`.
	fn row(&self, label: &str) -> NodeId {
		let ui = &self.app.ui;
		ui.query_all(".da-side-rows .da-srow-lbl")
			.unwrap()
			.into_iter()
			.find(|named| ui.text_content(*named) == label)
			.unwrap_or_else(|| panic!("no row {label}"))
	}

	/// The loaded rows' labels.
	fn labels(&self) -> Vec<String> {
		sidebar::rows(&self.app.ui, self.sidebar())
			.into_iter()
			.map(|(_, label)| label)
			.collect()
	}

	/// Names of the database's functions that `keep` keeps.
	fn names(&self, keep: impl Fn(&str) -> bool) -> Vec<String> {
		self
			.database
			.functions
			.iter()
			.map(|f| f.name.clone())
			.filter(|name| keep(name))
			.collect()
	}

	fn node(&self, selector: &str) -> NodeId {
		self.app.ui.query_all(selector).unwrap()[0]
	}

	/// Scrolls the list to the end of what is loaded.
	fn scroll_to_end(&mut self) {
		let list = self.node(".da-side-list");
		self
			.app
			.ui
			.scroll_to(list, 0.0, 1e9, ScrollBehavior::Instant);
	}

	fn filter(&mut self, text: &str) {
		sidebar::on_filter_changed(&mut self.app, self.id, text.to_owned());
	}

	fn press(&mut self, key: Key) {
		self.app.ui.handle_input(InputEvent::KeyDown {
			key,
			mods: Modifiers::default(),
			repeat: false,
			physical: Default::default(),
		});
		self.settle();
	}

	/// The label of the row the arrow keys are on.
	fn cursor(&self) -> Option<String> {
		let input = self.node(".da-side-filter");
		let id = self
			.app
			.ui
			.attr(input, "aria-activedescendant")?
			.text()?
			.into_owned();
		let row = self.app.ui.get_element_by_id(&id)?;
		assert!(self.app.ui.matches(row, "[aria-selected=true]"));
		let label = self.app.ui.query_all_in(row, ".da-srow-lbl").unwrap()[0];
		Some(self.app.ui.text_content(label))
	}
}

#[test]
fn scrolling_loads_every_function_once() {
	let mut bench = Bench::new(false);
	assert_eq!(bench.labels().len(), pages::PAGE);
	for _ in 0..=FUNCTIONS as usize / pages::PAGE {
		bench.scroll_to_end();
		bench.settle();
	}
	assert_eq!(bench.labels(), bench.names(|_| true));
}

#[test]
fn a_page_still_coming_never_joins_another_filters_rows() {
	let mut bench = Bench::new(false);
	bench.scroll_to_end();
	let second_page = bench.asked();
	assert_eq!(second_page.len(), 1, "{second_page:?}");

	bench.filter("socket");
	bench.answer(&second_page[0]);
	let search = bench.asked();
	assert_eq!(bench.labels().len(), pages::PAGE, "the late page is dropped");
	for op in &search {
		bench.answer(op);
	}
	let sockets = bench.names(|name| name.contains("socket"));
	assert_eq!(bench.labels(), sockets[..pages::PAGE]);

	// Cleared with the search's second page on its way, then scrolled before
	// the first page of everything is here.
	bench.scroll_to_end();
	let more_sockets = bench.asked();
	assert_eq!(more_sockets.len(), 1, "{more_sockets:?}");
	bench.filter("");
	bench.scroll_to_end();
	bench.answer(&more_sockets[0]);
	assert_eq!(bench.labels(), sockets[..pages::PAGE]);
	bench.scroll_to_end();
	bench.settle();
	let all = bench.names(|_| true);
	assert_eq!(bench.labels(), all[..pages::PAGE]);
	bench.scroll_to_end();
	bench.settle();
	assert_eq!(bench.labels(), all[..2 * pages::PAGE]);
}

#[test]
fn a_page_lost_with_its_backend_does_not_block_the_next_one() {
	let mut bench = Bench::new(false);
	bench.scroll_to_end();
	assert_eq!(bench.asked().len(), 1);

	disasm::switch_slice(&mut bench.app, bench.id, "arm64".into());
	let (session, peer) = DisasmSession::pair(stencil_thread::Wake::Noop);
	bench.app.disasm.sessions.insert(bench.id, session);
	bench.peer = peer;
	bench.filter("socket");
	bench.peer.send(bench.database.opened());
	bench.settle();
	let sockets = bench.names(|name| name.contains("socket"));
	assert_eq!(bench.labels(), sockets[..pages::PAGE]);
}

#[test]
fn a_folder_page_never_joins_an_earlier_searchs_results() {
	let mut bench = Bench::new(true);
	pages::toggle_folder(&mut bench.app, bench.id, "/ui");
	bench.settle();
	let held = bench.database.functions[741].name.clone();
	bench.filter(&held);
	bench.settle();

	bench.filter("");
	let asked = bench.asked();
	let (folders, root): (Vec<_>, Vec<_>) = asked.into_iter().partition(
		|(_, op)| matches!(op, DisasmOp::ListFunctions { folder: Some(path), .. } if path == "/ui"),
	);
	assert_eq!((root.len(), folders.len()), (1, 1), "{root:?} {folders:?}");
	bench.fail(&root[0]);
	bench.answer(&folders[0]);
	assert_eq!(bench.labels(), [held]);
}

#[test]
fn a_folder_that_failed_to_load_opens_on_the_next_try() {
	let mut bench = Bench::new(true);
	let closed = bench.labels();
	pages::toggle_folder(&mut bench.app, bench.id, "/ui");
	let asked = bench.asked();
	assert_eq!(asked.len(), 1, "{asked:?}");
	bench.fail(&asked[0]);
	assert_eq!(bench.labels(), closed);

	pages::toggle_folder(&mut bench.app, bench.id, "/ui");
	bench.settle();
	assert_eq!(bench.labels()[2], bench.database.functions[740].name);
}

#[test]
fn clearing_a_search_keeps_its_results_apart_from_the_folders() {
	let mut bench = Bench::new(true);
	pages::toggle_folder(&mut bench.app, bench.id, "/ui");
	bench.settle();
	let tree = bench.labels();
	assert_eq!(tree[..2], ["net", "ui"]);

	// One of the open folder's own functions.
	let held = bench.database.functions[741].name.clone();
	bench.filter(&held);
	bench.settle();
	assert_eq!(bench.labels(), std::slice::from_ref(&held));

	bench.filter("");
	bench.draw();
	assert_eq!(bench.labels(), [held], "the results stay until the tree is here");
	// `answer` checks the rows after every single reply.
	bench.settle();
	assert_eq!(bench.labels(), tree);
}

#[test]
fn a_moved_function_shows_only_where_it_went() {
	let mut bench = Bench::new(true);
	pages::toggle_folder(&mut bench.app, bench.id, "/ui");
	bench.settle();
	let (ea, name) = {
		let f = &bench.database.functions[741];
		(f.ea, f.name.clone())
	};
	for (from, folder) in [("/ui", "/"), ("/", "/ui")] {
		let link = FunctionLink { ea, folder: from.into() };
		let op = DisasmOp::MoveFunctions { functions: vec![link], folder: folder.into() };
		disasm::send_op(&mut bench.app, bench.id, op);
		bench.settle();
		assert_eq!(bench.held("/ui").contains(&ea), folder == "/ui");
		assert_eq!(
			bench
				.labels()
				.iter()
				.filter(|label| **label == name)
				.count(),
			1
		);
	}
}

/// A database listing functions 100, 600 and 745 in both `/net` and `/ui`,
/// with both folders open.
fn overlapping() -> Bench {
	let mut database = Database::new(FUNCTIONS, true);
	for i in [100, 600, 745] {
		let ea = database.functions[i].ea;
		database.links.insert(ea, vec!["/net".into(), "/ui".into()]);
	}
	let mut bench = Bench::over(database);
	for folder in ["/net", "/ui"] {
		pages::toggle_folder(&mut bench.app, bench.id, folder);
		bench.settle();
	}
	bench
}

#[test]
fn folders_sharing_functions_load_whole_whichever_is_open() {
	let mut bench = overlapping();
	let listed = |bench: &Bench, folder: &str| -> Vec<u64> {
		let database = &bench.database;
		let eas = database.functions.iter().map(|f| f.ea);
		eas.filter(|ea| {
			database
				.folders_of(*ea)
				.iter()
				.any(|holder| holder == folder)
		})
		.collect()
	};
	let (net, ui) = (listed(&bench, "/net"), listed(&bench, "/ui"));
	assert_eq!(bench.held("/net"), net[..pages::PAGE]);
	assert_eq!(bench.held("/ui"), ui);

	pages::toggle_folder(&mut bench.app, bench.id, "/ui");
	bench.settle();
	assert_eq!(bench.held("/net"), net[..pages::PAGE], "closing one leaves the other");
	pages::more(&mut bench.app, bench.id, SideTab::Functions, Some("/net".into()));
	bench.settle();
	assert_eq!(bench.held("/net"), net);
}

#[test]
fn a_function_leaves_the_folder_it_was_clicked_in() {
	for (clicked, other) in [("/ui", "/net"), ("/net", "/ui")] {
		let mut bench = overlapping();
		if clicked == "/ui" {
			// Its rows are out of sight under the longer folder's.
			pages::toggle_folder(&mut bench.app, bench.id, "/net");
		} else {
			let list = bench.node(".da-side-list");
			bench
				.app
				.ui
				.scroll_to(list, 0.0, 100.0 * 24.0, ScrollBehavior::Instant);
		}
		bench.settle();
		let (ea, name) = {
			let f = &bench.database.functions[100];
			(f.ea, f.name.clone())
		};
		let row = bench.row(&name);
		bench.click(row, PointerButton::Secondary);
		bench.choose("Move to folder");
		bench.choose("Remove from folder");
		let asked = bench.asked();
		assert!(
			asked.iter().any(|(_, op)| matches!(op,
				DisasmOp::MoveFunctions { functions, folder }
					if folder == "/" && functions == &[FunctionLink { ea, folder: clicked.into() }])),
			"{asked:?}"
		);
		for op in &asked {
			bench.answer(op);
		}
		bench.settle();
		assert_eq!(bench.database.folders_of(ea), [other]);
		assert!(!bench.held(clicked).contains(&ea));
	}
}

#[test]
fn a_failed_edit_shows_what_it_left_behind() {
	let mut bench = Bench::new(true);
	pages::toggle_folder(&mut bench.app, bench.id, "/ui");
	bench.settle();
	let ea = bench.database.functions[741].ea;
	let link = FunctionLink { ea, folder: "/ui".into() };
	let op = DisasmOp::MoveFunctions { functions: vec![link], folder: "/net".into() };
	disasm::send_op(&mut bench.app, bench.id, op);
	let asked = bench.asked();
	assert_eq!(asked.len(), 1, "{asked:?}");
	// The link is gone and could not be put back.
	bench.database.links.remove(&ea);
	let result = Err(DisasmError::Worker("not fully restored".into()));
	bench
		.peer
		.send(DisasmEvent::Reply { ticket: asked[0].0, result, dirty: true });
	bench.draw();
	assert!(bench.view().dirty);
	// The fixture calls every later answer clean, so only the lists are left.
	bench.settle();
	assert!(!bench.held("/ui").contains(&ea));
	let folders = &bench.view().sidebar.folders;
	assert_eq!(folders.iter().find(|f| f.path == "/ui").unwrap().functions, 19);
}

#[test]
fn a_refresh_keeps_every_row_of_a_long_list() {
	const LOADED: usize = 20_000 + pages::PAGE;
	let mut bench = Bench::over(Database::new(LOADED as u64 + 100, false));
	while bench.view().sidebar.functions.len() < LOADED {
		bench.scroll_to_end();
		bench.settle();
	}
	let list = bench.node(".da-side-list");
	bench
		.app
		.ui
		.scroll_to(list, 0.0, 20_200.0 * 24.0, ScrollBehavior::Instant);
	bench.settle();
	let scrolled = bench.app.ui.node(list).scroll[1];
	let loaded = bench.view().sidebar.functions.len();

	bench.database.functions[20_210].name = "renamed".into();
	let link = FunctionLink { ea: FIRST_EA, folder: "/".into() };
	let op = DisasmOp::MoveFunctions { functions: vec![link], folder: "/".into() };
	disasm::send_op(&mut bench.app, bench.id, op);
	loop {
		let asked = bench.asked();
		if asked.is_empty() {
			break;
		}
		for op in &asked {
			if let DisasmOp::ListFunctions { limit, .. } = op.1 {
				assert!(limit <= 20_000, "one request asks for {limit}");
			}
			bench.answer(op);
			assert_eq!(bench.view().sidebar.functions.len(), loaded);
		}
	}
	assert_eq!(bench.labels()[20_210], "renamed");
	assert_eq!(bench.app.ui.node(list).scroll[1], scrolled);
}

#[test]
fn only_rows_near_the_screen_are_formatted() {
	let mut bench = Bench::new(false);
	for _ in 0..5 {
		bench.scroll_to_end();
		while let [op, rest @ ..] = bench.asked().as_slice() {
			for (ticket, op) in std::iter::once(op).chain(rest) {
				let reply = bench.database.reply(*ticket, op);
				bench.peer.send(reply);
			}
		}
	}
	assert!(bench.view().sidebar.functions.len() >= 5 * pages::PAGE);
	let formatted = sidebar::formatted_rows(&bench.app.ui, bench.sidebar());
	assert!((1..pages::PAGE).contains(&formatted), "{formatted} rows formatted");
}

#[test]
fn a_filter_over_static_names_pages_through_every_match() {
	let mut bench = Bench::new(false);
	let mut functions = bench.database.functions.clone();
	for f in functions.iter_mut().skip(1300) {
		f.name = "other".into();
	}
	for f in &mut functions[..1300] {
		f.name = format!("match_{:x}", f.ea);
	}
	let view = world::view_mut(&mut bench.app, bench.id).unwrap();
	view.static_snap = Some(StaticSnapshot { functions, ..StaticSnapshot::default() });
	view.phase = BackendPhase::Fallback("no backend".into());
	disasm::set_side_tab(&mut bench.app, bench.id, SideTab::Names);
	bench.filter("match");
	bench.settle();
	assert_eq!(bench.labels().len(), pages::PAGE);
	for _ in 0..3 {
		bench.scroll_to_end();
		bench.settle();
	}
	let labels = bench.labels();
	assert_eq!(labels.len(), 1300);
	assert!(labels.iter().all(|label| label.starts_with("match")));
	assert_eq!(bench.app.ui.text_content(bench.node(".da-side-foot")), "1300 of 1300");
}

#[test]
fn the_tree_has_one_selection_apart_from_the_function_in_view() {
	let mut bench = Bench::new(true);
	pages::toggle_folder(&mut bench.app, bench.id, "/net");
	bench.settle();
	disasm::jump_to(&mut bench.app, bench.id, FIRST_EA);
	bench.settle();
	let marked = |bench: &Bench, selector: &str| -> Vec<String> {
		let ui = &bench.app.ui;
		let rows = ui.query_all(selector).unwrap();
		rows
			.into_iter()
			.map(|row| ui.text_content(ui.query_all_in(row, ".da-srow-lbl").unwrap()[0]))
			.collect()
	};
	let current = [bench.database.functions[0].name.clone()];
	assert_eq!(marked(&bench, "[role=treeitem][aria-current=true]"), current);
	assert!(marked(&bench, "[role=treeitem][aria-selected=true]").is_empty());

	let input = bench.node(".da-side-filter");
	bench.app.ui.focus(input);
	bench.press(Key::Down);
	assert_eq!(marked(&bench, "[role=treeitem][aria-selected=true]"), ["net"]);
	assert_eq!(marked(&bench, "[role=treeitem][aria-current=true]"), current);

	// The tree's cursor is no other table's.
	disasm::toggle_bookmark(&mut bench.app, bench.id, FIRST_EA);
	disasm::set_side_tab(&mut bench.app, bench.id, SideTab::Bookmarks);
	bench.settle();
	assert_eq!(marked(&bench, ".da-side-rows .da-srow.on").len(), 1);
}

#[test]
fn only_a_failed_folder_edit_loads_the_functions_again() {
	let mut bench = Bench::new(true);
	disasm::undo(&mut bench.app, bench.id);
	let asked = bench.asked();
	assert_eq!(asked.len(), 1, "{asked:?}");
	bench.fail(&asked[0]);
	assert!(bench.asked().is_empty());
}

#[test]
fn jumping_into_a_closed_folder_loads_that_function() {
	for surface in [StageSurface::Graph, StageSurface::Pseudo] {
		let mut bench = Bench::new(true);
		disasm::set_primary_surface(&mut bench.app, bench.id, surface);
		bench.settle();
		let target = FIRST_EA + 10 * STRIDE;
		assert!(bench.view().sidebar.function(target).is_none(), "its folder is closed");
		disasm::jump_to(&mut bench.app, bench.id, target + 4);
		let mut loaded = Vec::new();
		loop {
			let asked = bench.asked();
			if asked.is_empty() {
				break;
			}
			for op in &asked {
				match &op.1 {
					DisasmOp::Cfg { func_ea } | DisasmOp::DecompileEx { func_ea, .. } => {
						loaded.push(*func_ea);
					},
					_ => {},
				}
				bench.answer(op);
			}
		}
		assert!(!loaded.is_empty() && loaded.iter().all(|ea| *ea == target), "{loaded:x?}");
		assert_eq!(bench.view().current_func_ea, Some(target));
	}
}

#[test]
fn a_late_answer_does_not_take_the_view_back() {
	let mut bench = Bench::new(true);
	disasm::set_primary_surface(&mut bench.app, bench.id, StageSurface::Graph);
	bench.settle();
	let (first, second) = (FIRST_EA + 10 * STRIDE, FIRST_EA + 20 * STRIDE);
	disasm::jump_to(&mut bench.app, bench.id, first);
	let asked = bench.asked();
	disasm::jump_to(&mut bench.app, bench.id, second);
	for op in &asked {
		bench.answer(op);
	}
	let graphs: Vec<_> = bench
		.asked()
		.into_iter()
		.inspect(|op| bench.answer(op))
		.collect();
	assert!(
		!graphs
			.iter()
			.any(|(_, op)| matches!(op, DisasmOp::Cfg { func_ea } if *func_ea == first))
	);
	bench.settle();
	assert_eq!(bench.view().current_func_ea, Some(second));
}

#[test]
fn the_keyboard_opens_closes_and_leaves_folders() {
	let mut bench = Bench::new(true);
	let input = bench.node(".da-side-filter");
	bench.app.ui.focus(input);
	bench.press(Key::Down);
	assert_eq!(bench.cursor().as_deref(), Some("net"));
	bench.press(Key::Right);
	assert_eq!(bench.labels()[..3], ["net", "dhcp", "parse_packet_0"]);
	assert_eq!(bench.cursor().as_deref(), Some("net"), "opening keeps the cursor");
	bench.press(Key::Right);
	assert_eq!(bench.cursor().as_deref(), Some("dhcp"));
	bench.press(Key::Down);
	assert_eq!(bench.cursor().as_deref(), Some("parse_packet_0"));
	bench.press(Key::Left);
	assert_eq!(bench.cursor().as_deref(), Some("net"), "left goes to the folder around");
	bench.press(Key::Left);
	assert_eq!(bench.labels()[..2], ["net", "ui"]);
	bench.press(Key::Enter);
	assert_eq!(bench.labels()[..2], ["net", "dhcp"]);
	bench.press(Key::Down);
	bench.press(Key::Down);
	bench.press(Key::Enter);
	assert_eq!(bench.view().cursor_ea, FIRST_EA, "enter jumps to a function");
}

#[test]
fn a_new_folder_is_named_in_a_field_row() {
	let mut bench = Bench::new(true);
	let button = bench.node("[aria-label='New folder…']");
	let link = FunctionLink { ea: FIRST_EA, folder: "/net".into() };
	menus::new_folder(&mut bench.app, bench.id, button, "/net", vec![link.clone()]);
	bench.draw();
	assert!(bench.app.ui.query_all(".da-modal").unwrap().is_empty());
	let field = bench.app.ui.focused().expect("the name field");
	assert!(bench.app.ui.closest(field, ".tn-rename").is_some());
	bench.app.ui.handle_input(InputEvent::Text("http".into()));
	bench.app.ui.handle_input(InputEvent::KeyDown {
		key:      Key::Enter,
		mods:     Modifiers::default(),
		repeat:   false,
		physical: Default::default(),
	});
	bench.draw();
	let asked = bench.asked();
	assert!(
		asked.iter().any(|(_, op)| matches!(op,
			DisasmOp::CreateFunctionFolder { path, functions }
				if path == "/net/http" && functions == std::slice::from_ref(&link))),
		"{asked:?}"
	);
	assert!(bench.app.menus.root().is_none(), "the field closed");
}
