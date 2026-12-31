//! Paged loading of the navigator's tables.
//!
//! A table loads [`PAGE`] rows at a time, by offset, as its end scrolls near.
//! The Functions table is a tree when the backend has function folders: what
//! no folder holds, plus one list per open folder. A text filter searches
//! every function instead, so its results are one flat list. A function that
//! several folders list has a row in each.

use std::rc::Rc;

use stencil_disasm::{
	DisasmOp, DisasmReply, FunctionFolder, FunctionInfo, PagedList, static_list_names,
};

use super::{BackendPhase, DisasmView, PendingKind, SidebarState, submit_op};
use crate::{session::disasm::SideTab, view::Tern};

/// Rows per page.
pub const PAGE: usize = 500;
/// Most rows one request asks for (the workers' own page limit).
const MAX_PAGE: u64 = 20_000;

/// A list being paged, as of one state of the filter and sort.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageKey {
	/// The table.
	pub tab:    SideTab,
	/// The open folder whose functions these are; `None` is the table itself.
	pub folder: Option<String>,
	/// [`SidebarState::filter_seq`] the page was asked for at.
	pub seq:    u64,
}

/// Rows of a list on their way. More than one request brings ([`MAX_PAGE`])
/// come one request after another and join the list together, so that it never
/// shows a part of them.
#[derive(Debug)]
pub struct Load {
	key:  PageKey,
	/// Offset of the page asked for: any other answers a load this replaced.
	next: u64,
	/// Offset the load ends at.
	end:  u64,
	/// What came so far.
	held: Option<DisasmReply>,
}

impl SidebarState {
	/// Every function loaded so far, those of open folders included.
	pub fn loaded_functions(&self) -> impl Iterator<Item = &FunctionInfo> {
		self
			.functions
			.iter()
			.chain(self.open_folders.values().flat_map(|list| &list.items))
			.map(Rc::as_ref)
	}

	/// The loaded function starting at `ea`.
	pub fn function(&self, ea: u64) -> Option<&FunctionInfo> {
		self.loaded_functions().find(|f| f.ea == ea)
	}

	/// Whether the Functions table shows folders: its loaded rows decide, not
	/// the filter, whose own rows may still be on their way.
	pub const fn shows_folders(&self) -> bool {
		self.functions_tree && !self.folders.is_empty()
	}

	/// Whether a page of `tab` (of `folder`'s functions) is on its way.
	pub fn is_loading(&self, tab: SideTab, folder: Option<&str>) -> bool {
		self
			.loading
			.iter()
			.map(|load| &load.key)
			.any(|key| key.tab == tab && key.seq == self.filter_seq && key.folder.as_deref() == folder)
	}

	/// The query behind the rows `tab` shows. The backend's tables keep the
	/// last one's until its answer comes; the rest filter what they hold.
	pub const fn rows_query(&self, tab: SideTab, ready: bool) -> u64 {
		match tab {
			SideTab::Segments | SideTab::Bookmarks | SideTab::Libs => self.filter_seq,
			_ if ready => self.loaded_seq[tab as usize],
			_ => self.filter_seq,
		}
	}

	/// Whether a page of `tab` for an earlier filter or sort is on its way.
	fn is_superseded(&self, tab: SideTab) -> bool {
		self
			.loading
			.iter()
			.map(|load| &load.key)
			.any(|key| key.tab == tab && key.seq != self.filter_seq)
	}

	/// Starts the lists over for a new filter or sort.
	pub const fn query_changed(&mut self) {
		self.selected_idx = 0;
		self.tree_row = None;
		self.filter_seq = self.filter_seq.wrapping_add(1);
		self.rev = self.rev.wrapping_add(1);
	}
}

/// Whether the filter and sort call for the Functions table as a tree.
fn wants_tree(view: &DisasmView) -> bool {
	view.meta.capabilities.function_folders && view.sidebar.filter.trim().is_empty()
}

/// Loads `tab` from its start, as far as `rows`.
fn load(app: &mut Tern, id: u64, tab: SideTab, rows: impl Fn(usize) -> usize) {
	let Some(view) = app.stage.registered::<DisasmView>(id) else {
		return;
	};
	let table = rows(loaded(view, tab));
	let folders: Vec<(String, usize)> = if tab == SideTab::Functions && wants_tree(view) {
		view
			.sidebar
			.open_folders
			.iter()
			.map(|(path, list)| (path.clone(), rows(list.items.len())))
			.collect()
	} else {
		Vec::new()
	};
	fetch(app, id, tab, None, 0, table);
	for (path, rows) in folders {
		fetch(app, id, tab, Some(path), 0, rows);
	}
}

/// Loads the first page of `tab`.
///
/// A search can take the worker seconds, so while it is on one for an earlier
/// filter the new one waits for it ([`answered`]), and only the last of a typed
/// word's filters is searched.
pub fn restart(app: &mut Tern, id: u64, tab: SideTab) {
	let superseded = app
		.stage
		.registered::<DisasmView>(id)
		.is_some_and(|v| v.sidebar.is_superseded(tab));
	if !superseded {
		load(app, id, tab, |_| PAGE);
	}
}

/// Takes the worker's answer for the page of `key` at `offset` (`None`: it
/// failed), then asks for the rest of the load, or for what the filter and sort
/// became meanwhile.
pub fn answered(app: &mut Tern, id: u64, key: &PageKey, offset: u64, reply: Option<DisasmReply>) {
	let Some(view) = app.stage.registered_mut::<DisasmView>(id) else {
		return;
	};
	let loading = &mut view.sidebar.loading;
	let Some(at) = loading
		.iter()
		.position(|load| load.key == *key && load.next == offset)
	else {
		return;
	};
	let mut load = loading.swap_remove(at);
	if key.seq != view.sidebar.filter_seq {
		restart(app, id, key.tab);
	} else if let Some(reply) = reply {
		let (rows, total) = extent(&reply);
		load.next += rows;
		let whole = match load.held.take() {
			Some(held) => join(held, reply),
			None => reply,
		};
		if rows > 0
			&& load.next < load.end.min(total)
			&& let Some(op) = request(view, key, load.next, load.end)
		{
			let kind = PendingKind::Page { key: key.clone(), offset: load.next };
			load.held = Some(whole);
			view.sidebar.loading.push(load);
			submit_op(app, id, op, kind);
		} else {
			apply(view, key, whole);
		}
	} else if let Some(path) = &key.folder
		&& view
			.sidebar
			.open_folders
			.get(path)
			.is_some_and(|list| list.items.is_empty())
	{
		// Closed again, so that opening it asks once more.
		view.sidebar.open_folders.remove(path);
		view.sidebar.rev = view.sidebar.rev.wrapping_add(1);
	}
}

/// Loads again the rows `tab` already shows, after the database changed.
pub fn refresh(app: &mut Tern, id: u64, tab: SideTab) {
	// An earlier filter's rows are about to go: only its first page is due.
	let current = app
		.stage
		.registered::<DisasmView>(id)
		.is_some_and(|v| v.sidebar.loaded_seq[tab as usize] == v.sidebar.filter_seq);
	load(app, id, tab, |loaded| if current { loaded.max(PAGE) } else { PAGE });
}

/// Loads the folders of the Functions table, where the backend has them.
pub fn refresh_folders(app: &mut Tern, id: u64) {
	let Some(view) = app.stage.registered::<DisasmView>(id) else {
		return;
	};
	if view.phase == BackendPhase::Ready && view.meta.capabilities.function_folders {
		let named_only = view.sidebar.named_only;
		submit_op(
			app,
			id,
			DisasmOp::ListFunctionFolders { named_only },
			PendingKind::FunctionFolders,
		);
	}
}

/// Loads the page after the last one loaded, unless it is on its way.
pub fn more(app: &mut Tern, id: u64, tab: SideTab, folder: Option<String>) {
	let Some(view) = app.stage.registered::<DisasmView>(id) else {
		return;
	};
	if view.sidebar.is_loading(tab, folder.as_deref()) {
		return;
	}
	if view.sidebar.loaded_seq[tab as usize] != view.sidebar.filter_seq {
		// The rows showing are an earlier filter's: nothing extends them.
		if !view.sidebar.is_loading(tab, None) {
			restart(app, id, tab);
		}
		return;
	}
	let offset = match &folder {
		None => loaded(view, tab),
		Some(path) => match view.sidebar.open_folders.get(path) {
			Some(list) => list.items.len(),
			None => return,
		},
	};
	fetch(app, id, tab, folder, offset, offset + PAGE);
}

/// Loads `tab`, now showing, when it holds an earlier filter's or sort's rows.
pub fn shown(app: &mut Tern, id: u64, tab: SideTab) {
	let stale = app
		.stage
		.registered::<DisasmView>(id)
		.is_some_and(|v| v.sidebar.loaded_seq[tab as usize] != v.sidebar.filter_seq);
	if stale {
		restart(app, id, tab);
	}
}

/// Opens or closes a function folder.
pub fn toggle_folder(app: &mut Tern, id: u64, path: &str) {
	let Some(view) = app.stage.registered_mut::<DisasmView>(id) else {
		return;
	};
	let tree = wants_tree(view);
	let side = &mut view.sidebar;
	side.rev = side.rev.wrapping_add(1);
	if side.open_folders.remove(path).is_none() {
		side
			.open_folders
			.insert(path.to_owned(), PagedList::default());
		if tree {
			fetch(app, id, SideTab::Functions, Some(path.to_owned()), 0, PAGE);
		}
	}
	app.render();
}

const fn loaded(view: &DisasmView, tab: SideTab) -> usize {
	let side = &view.sidebar;
	match tab {
		SideTab::Functions => side.functions.len(),
		SideTab::Names => view.names.items.len(),
		SideTab::Strings => side.strings.len(),
		SideTab::Types => side.types.len(),
		SideTab::Imports => side.imports.len(),
		SideTab::Exports => side.exports.len(),
		SideTab::Problems => view.problems.items.len(),
		SideTab::Segments | SideTab::Bookmarks | SideTab::Libs => 0,
	}
}

/// Loads the rows from `offset` to `end` of a list, in place of what it was
/// loading.
fn fetch(app: &mut Tern, id: u64, tab: SideTab, folder: Option<String>, offset: usize, end: usize) {
	let Some(view) = app.stage.registered_mut::<DisasmView>(id) else {
		return;
	};
	let (offset, end) = (offset as u64, end as u64);
	let key = PageKey { tab, folder, seq: view.sidebar.filter_seq };
	if view.phase != BackendPhase::Ready {
		if tab == SideTab::Names
			&& let Some(snap) = &view.static_snap
		{
			let limit = u32::try_from(end - offset).unwrap_or(u32::MAX);
			let filter = Some(view.sidebar.filter.as_str());
			let page = static_list_names(snap, offset, limit, filter, view.sidebar.sort);
			apply(view, &key, DisasmReply::Names(page));
			app.render();
		}
		return;
	}
	let Some(op) = request(view, &key, offset, end) else {
		return;
	};
	view.sidebar.loading.retain(|load| load.key != key);
	view
		.sidebar
		.loading
		.push(Load { key: key.clone(), next: offset, end, held: None });
	submit_op(app, id, op, PendingKind::Page { key, offset });
}

/// The request for the rows of `key` from `offset`, up to `end`.
fn request(view: &DisasmView, key: &PageKey, offset: u64, end: u64) -> Option<DisasmOp> {
	let filter = view.sidebar.filter.trim();
	let filter = (!filter.is_empty()).then(|| filter.to_owned());
	let sort = view.sidebar.sort;
	let limit = end.saturating_sub(offset).min(MAX_PAGE) as u32;
	Some(match key.tab {
		SideTab::Functions => {
			let folder = key
				.folder
				.clone()
				.or_else(|| wants_tree(view).then(|| String::from("/")));
			let named_only = view.sidebar.named_only;
			DisasmOp::ListFunctions { offset, limit, filter, sort, named_only, folder }
		},
		SideTab::Names => DisasmOp::ListNames { offset, limit, filter, sort },
		SideTab::Strings => DisasmOp::ListStrings { offset, limit, filter, sort },
		SideTab::Types => DisasmOp::ListTypes { offset, limit, filter },
		SideTab::Imports => DisasmOp::ListImports { offset, limit, filter },
		SideTab::Exports => DisasmOp::ListExports { offset, limit, filter },
		SideTab::Problems => DisasmOp::ListProblems { offset, limit },
		SideTab::Segments | SideTab::Bookmarks | SideTab::Libs => return None,
	})
}

/// The rows a page holds and how many its whole list has.
const fn extent(page: &DisasmReply) -> (u64, u64) {
	const fn of<T>(page: &PagedList<T>) -> (u64, u64) {
		(page.items.len() as u64, page.total)
	}
	match page {
		DisasmReply::Functions(page) => of(page),
		DisasmReply::Names(page) => of(page),
		DisasmReply::Strings(page) => of(page),
		DisasmReply::Types(page) => of(page),
		DisasmReply::Imports(page) => of(page),
		DisasmReply::Exports(page) => of(page),
		DisasmReply::Problems(page) => of(page),
		_ => (0, 0),
	}
}

/// `held` with the rows of `page`, the one after it.
fn join(held: DisasmReply, page: DisasmReply) -> DisasmReply {
	fn both<T>(mut held: PagedList<T>, page: PagedList<T>) -> PagedList<T> {
		held.items.extend(page.items);
		held.total = page.total;
		held
	}
	match (held, page) {
		(DisasmReply::Functions(a), DisasmReply::Functions(b)) => DisasmReply::Functions(both(a, b)),
		(DisasmReply::Names(a), DisasmReply::Names(b)) => DisasmReply::Names(both(a, b)),
		(DisasmReply::Strings(a), DisasmReply::Strings(b)) => DisasmReply::Strings(both(a, b)),
		(DisasmReply::Types(a), DisasmReply::Types(b)) => DisasmReply::Types(both(a, b)),
		(DisasmReply::Imports(a), DisasmReply::Imports(b)) => DisasmReply::Imports(both(a, b)),
		(DisasmReply::Exports(a), DisasmReply::Exports(b)) => DisasmReply::Exports(both(a, b)),
		(DisasmReply::Problems(a), DisasmReply::Problems(b)) => DisasmReply::Problems(both(a, b)),
		(held, _) => held,
	}
}

/// Puts a page in its list.
fn apply(view: &mut DisasmView, key: &PageKey, reply: DisasmReply) {
	let tree = wants_tree(view);
	let side = &mut view.sidebar;
	match (reply, &key.folder) {
		(DisasmReply::Functions(page), None) => {
			if page.offset == 0 {
				side.functions_tree = tree;
				if side.loaded_seq[key.tab as usize] != key.seq {
					// The folders' functions, in this query's order, come next.
					for list in side.open_folders.values_mut() {
						*list = PagedList::default();
					}
				}
			}
			merge(&mut side.functions, &mut side.functions_total, page);
		},
		(DisasmReply::Functions(page), Some(path)) => {
			if !side.functions_tree || side.loaded_seq[key.tab as usize] != key.seq {
				// The rows showing are an earlier query's: its own root page failed
				// or is still to come, and asks for the folders again.
				return;
			}
			if let Some(list) = side.open_folders.get_mut(path) {
				merge(&mut list.items, &mut list.total, page);
			}
		},
		(DisasmReply::Names(page), _) => merge(&mut view.names.items, &mut view.names.total, page),
		(DisasmReply::Strings(page), _) => merge(&mut side.strings, &mut side.strings_total, page),
		(DisasmReply::Types(page), _) => merge(&mut side.types, &mut side.types_total, page),
		(DisasmReply::Imports(page), _) => merge(&mut side.imports, &mut side.imports_total, page),
		(DisasmReply::Exports(page), _) => merge(&mut side.exports, &mut side.exports_total, page),
		(DisasmReply::Problems(page), _) => {
			merge(&mut view.problems.items, &mut view.problems.total, page);
		},
		_ => return,
	}
	side.loaded_seq[key.tab as usize] = key.seq;
	side.rev = side.rev.wrapping_add(1);
}

/// Takes the folders the database has now, closing those that are gone.
pub fn apply_folders(view: &mut DisasmView, folders: Vec<FunctionFolder>) {
	let side = &mut view.sidebar;
	side
		.open_folders
		.retain(|path, _| folders.iter().any(|f| f.path == *path));
	side.folders = folders;
	side.rev = side.rev.wrapping_add(1);
}

/// A first page replaces the list, the one after its last row extends it, and
/// any other answers a list that has since been replaced.
fn merge<T>(items: &mut Vec<Rc<T>>, total: &mut u64, page: PagedList<T>) {
	let rows = page.items.into_iter().map(Rc::new);
	if page.offset == 0 {
		*items = rows.collect();
	} else if page.offset == items.len() as u64 {
		items.extend(rows);
	} else {
		return;
	}
	*total = page.total;
}

#[cfg(test)]
mod tests {
	use super::*;

	fn page(offset: u64, items: &[u32]) -> PagedList<u32> {
		PagedList { total: 5, offset, items: items.to_vec() }
	}

	#[test]
	fn pages_extend_a_list_only_where_it_ends() {
		let (mut items, mut total) = (Vec::new(), 0);
		merge(&mut items, &mut total, page(0, &[1, 2]));
		merge(&mut items, &mut total, page(2, &[3, 4]));
		assert_eq!((items.as_slice(), total), (&[1, 2, 3, 4].map(Rc::new)[..], 5));
		// Asked for twice, or for a list since reloaded shorter or longer.
		merge(&mut items, &mut total, page(2, &[3, 4]));
		merge(&mut items, &mut total, page(9, &[9]));
		assert_eq!(items, [1, 2, 3, 4].map(Rc::new));
		merge(&mut items, &mut total, page(0, &[7]));
		assert_eq!(items, [7].map(Rc::new));
	}
}
