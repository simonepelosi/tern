//! Workplanes: a plane of agents, each on a sheet of its own.
//!
//! A Workplane is a fullscreen block ([`super::fullscreen`]): it has its
//! tab to itself. What it shows is a plane the user pans and zooms, on
//! which blocks lie as sheets ([`Sheet`]): the agents it dispatched and the
//! terminal blocks moved onto it, each at a place of its own. The tab keeps
//! them ([`Tab::sheets`]): they are blocks of the tab (they show with it,
//! close with it and come back with it) but no part of its split tree, so
//! the Workplane stays the tab's only leaf.
//!
//! What floats over a pane elsewhere hangs off its sheet here ([`Tile`]):
//! a picture in picture asked for over a sheet (an agent's browser page, a
//! file opened floating) lies beside the sheet, tied to it by a thread, and
//! travels with it. Off the plane it floats over the pane again, and a
//! pane laid on a plane brings its pictures in picture along as tiles. So
//! does a file its agent wrote, which the window hangs there itself
//! ([`Session::hang_file`]).
//!
//! An agent block opened while a Workplane or a block on it has focus lies
//! on the plane ([`Session::dispatch`]); any other block gets a tab of its
//! own, as beside any fullscreen block. Only blocks running a program in a
//! terminal lie on a plane ([`Session::can_lie`]); any block hangs off a
//! sheet.
//!
//! A structure made elsewhere may hold sheets where none can lie: a window
//! holds each tab to the rule as it adopts one
//! ([`Session::settle_workplanes`]).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use stencil_kit::motion::plane::Cam;
use stencil_math::{Size, Vec2};

use super::{
	Body, LaunchRole, Pane, Session, Tab, Toast,
	file::{FileBlock, FileRef},
	hosts, pip,
};
use crate::layout::{self, Dir, Node, Pip, Sheet, Tile};

/// What a Workplane calls itself (its header, tab and palette rows).
pub const TITLE: &str = "Workplane";

/// A Workplane's own state: where its view looks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkplaneBlock {
	/// Where its view looks (`None` until the user moves it: the view
	/// frames the sheets).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub camera: Option<Cam>,
}

impl Pane {
	/// A Workplane in `cwd` (the directory of the pane it opened from, where
	/// the agents it dispatches start).
	pub(super) fn workplane_block(id: u64, cwd: PathBuf, block: WorkplaneBlock) -> Self {
		Self { body: Body::Workplane(block), ..Self::new(id, cwd, None) }
	}

	/// Whether it is a Workplane.
	pub const fn is_workplane(&self) -> bool {
		matches!(self.body, Body::Workplane(_))
	}

	/// A Workplane's state.
	pub const fn workplane(&self) -> Option<&WorkplaneBlock> {
		match &self.body {
			Body::Workplane(block) => Some(block),
			_ => None,
		}
	}

	/// A Workplane's state, mutably.
	pub const fn workplane_mut(&mut self) -> Option<&mut WorkplaneBlock> {
		match &mut self.body {
			Body::Workplane(block) => Some(block),
			_ => None,
		}
	}
}

impl Tab {
	/// The sheet pane `pane` is.
	pub fn sheet(&self, pane: u64) -> Option<&Sheet> {
		self.sheets.iter().find(|s| s.pane == pane)
	}

	/// The sheet pane `pane` is, or hangs off as a tile.
	pub fn sheet_of(&self, pane: u64) -> Option<&Sheet> {
		self.sheets.iter().find(|s| s.holds(pane))
	}

	/// [`Self::sheet_of`], mutably.
	fn sheet_of_mut(&mut self, pane: u64) -> Option<&mut Sheet> {
		self.sheets.iter_mut().find(|s| s.holds(pane))
	}

	/// Whether pane `pane` lies on its plane: a sheet, or a tile hanging
	/// off one.
	pub fn on_plane(&self, pane: u64) -> bool {
		self.sheet_of(pane).is_some()
	}

	/// The panes on its plane: each sheet, its tiles right after it.
	pub fn plane_panes(&self) -> impl Iterator<Item = u64> + '_ {
		self.sheets.iter().flat_map(Sheet::panes)
	}

	/// The leaf pane `pane` goes with: itself, the leaf a `PiP` floats
	/// over, or the Workplane a sheet or tile lies on.
	pub fn leaf_of(&self, pane: u64) -> u64 {
		if let Some(pip) = self.pip(pane) {
			return pip.owner;
		}
		match self.root {
			Node::Leaf(plane) if self.on_plane(pane) => plane,
			_ => pane,
		}
	}

	/// Puts pane `new` where pane `old` lies on its plane (a sheet, its
	/// tiles kept, or a tile); whether `old` lay there.
	pub(super) fn swap_on_plane(&mut self, old: u64, new: u64) -> bool {
		let Some(sheet) = self.sheet_of_mut(old) else {
			return false;
		};
		if sheet.pane == old {
			sheet.pane = new;
		}
		for tile in sheet.tiles.iter_mut().filter(|t| t.pane == old) {
			tile.pane = new;
		}
		true
	}
}

impl Session {
	/// Opens a Workplane in a tab of its own, in the focused pane's
	/// directory, and shows it; a chooser waiting alone in its tab gives it
	/// that tab ([`Self::take_choice`]). Returns its id.
	pub fn new_workplane(&mut self) -> u64 {
		tracing::debug!(kind = "workplane", "workplane requested");
		let cwd = self.start_dir();
		let id = self.id();
		self.push_pane(Pane::workplane_block(id, cwd, WorkplaneBlock::default()));
		self.open_beside(None, id);
		id
	}

	/// The Workplane pane `id` is, or lies on (a sheet or a tile).
	pub fn workplane_of(&self, id: u64) -> Option<u64> {
		let tab = &self.tabs[self.tab_of(id)?];
		let Node::Leaf(plane) = tab.root else {
			return None;
		};
		((id == plane || tab.on_plane(id)) && self.pane(plane).is_some_and(Pane::is_workplane))
			.then_some(plane)
	}

	/// Whether pane `pane` lies on a Workplane as a sheet.
	pub fn is_sheet(&self, pane: u64) -> bool {
		self.tabs.iter().any(|t| t.sheet(pane).is_some())
	}

	/// Whether pane `pane` lies on a Workplane: a sheet, or a tile hanging
	/// off one.
	pub fn on_plane(&self, pane: u64) -> bool {
		self.tabs.iter().any(|t| t.on_plane(pane))
	}

	/// Whether pane `pane` can lie on a plane as a sheet: a block running a
	/// program in a terminal (a shell or an agent).
	pub fn can_lie(&self, pane: u64) -> bool {
		self
			.pane(pane)
			.is_some_and(|p| p.body.is_program() && p.plugin.is_none())
	}

	/// Starts `command` (`None`: the shell) in `cwd` as a new sheet on
	/// Workplane `plane`, at the free place nearest `at` (`None`: beside
	/// the focused sheet, else where the view looks); it takes the tab's
	/// focus. Its id; `None` when `plane` is no Workplane in a tab.
	pub fn dispatch(
		&mut self,
		plane: u64,
		at: Option<Vec2>,
		cwd: impl Into<Option<PathBuf>>,
		command: Option<String>,
	) -> Option<u64> {
		self.dispatch_with(plane, at, cwd, command, LaunchRole::Auto)
	}

	/// A sheet opened by a split can opt out of agent detection.
	pub(super) fn dispatch_with(
		&mut self,
		plane: u64,
		at: Option<Vec2>,
		cwd: impl Into<Option<PathBuf>>,
		command: Option<String>,
		role: LaunchRole,
	) -> Option<u64> {
		let to = self
			.tab_of(plane)
			.filter(|_| self.pane(plane).is_some_and(Pane::is_workplane))?;
		let host = hosts::host_of(plane);
		let pane = self.add_pane_on(self.tabs[to].space, cwd, command, role, None, Some(to));
		let raised = self.id_on(host);
		let near = at.unwrap_or_else(|| self.sheet_start(to, plane));
		let tab = &mut self.tabs[to];
		let at = layout::sheet::spot(&tab.sheets, near);
		tab.sheets.push(Sheet::new(pane, at, raised));
		tab.focus = pane;
		tracing::debug!(id = pane, plane, "sheet dispatched");
		self.touch();
		Some(pane)
	}

	/// Where a sheet asked for without a place starts looking in tab `at`:
	/// beside the focused sheet (the one a focused tile hangs off), else
	/// where Workplane `plane`'s view looks.
	fn sheet_start(&self, at: usize, plane: u64) -> Vec2 {
		let tab = &self.tabs[at];
		tab.sheet_of(tab.focus)
			.map(layout::sheet::beside)
			.or_else(|| {
				let camera = self.pane(plane)?.workplane()?.camera?;
				Some(Vec2::new(camera.x, camera.y))
			})
			.unwrap_or(Vec2::ZERO)
	}

	/// Lays pane `pane` (a block of any tab, the glimpse or a parked pane,
	/// on the Workplane's host) on Workplane `plane` as a sheet, at the free
	/// place nearest `at` (`None`: [`Self::sheet_start`]). What floated
	/// over it hangs off it; it takes the tab's focus. False, nothing
	/// changed, when it is a sheet there already, cannot lie on a plane
	/// ([`Self::can_lie`]), or `plane` is no Workplane in a tab.
	pub fn lay(&mut self, pane: u64, plane: u64, at: Option<Vec2>) -> bool {
		let there = self
			.tab_of(plane)
			.filter(|_| self.pane(plane).is_some_and(Pane::is_workplane));
		let Some(there) = there else {
			return false;
		};
		if pane == plane
			|| !self.can_lie(pane)
			|| hosts::host_of(pane) != hosts::host_of(plane)
			|| self.tabs[there].sheet(pane).is_some()
		{
			return false;
		}
		let carried = if self.unpark(pane) {
			Vec::new()
		} else if self.tab_of(pane).is_some() {
			self.detach(pane)
		} else {
			return false;
		};
		// Its old tab may have closed.
		let Some(to) = self.tab_of(plane) else {
			return false;
		};
		let raised = self.id_on(hosts::host_of(pane));
		let near = at.unwrap_or_else(|| self.sheet_start(to, plane));
		let tab = &mut self.tabs[to];
		let mut sheet = Sheet::new(pane, layout::sheet::spot(&tab.sheets, near), raised);
		sheet.tiles = carried.iter().map(Tile::of).collect();
		tab.sheets.push(sheet);
		tab.focus = pane;
		tracing::debug!(id = pane, plane, "pane laid on a plane");
		self.touch();
		true
	}

	/// Hangs pane `pane` (a block of any tab, the glimpse or a parked pane,
	/// on the sheet's host) off the sheet `over` is or hangs off, as a
	/// tile; what floated over it hangs there too. The sheet takes the
	/// tab's focus, as the pane a block floats onto does. False, nothing
	/// changed, for a block that has its tab to itself, the sheet itself or
	/// one of its tiles, or when `over` lies on no plane.
	pub(super) fn hang(&mut self, pane: u64, over: u64) -> bool {
		let Some(sheet) = self.tabs.iter().find_map(|t| t.sheet_of(over)) else {
			return false;
		};
		let owner = sheet.pane;
		if sheet.holds(pane)
			|| self.indivisible(pane)
			|| hosts::host_of(pane) != hosts::host_of(owner)
		{
			return false;
		}
		let size = self
			.pip(pane)
			.map(|p| p.size)
			.or_else(|| self.tile(pane).map(|t| t.size))
			.or_else(|| self.pane(pane).map(pip::default_size));
		let Some(size) = size else {
			return false;
		};
		let carried = if self.unpark(pane) {
			Vec::new()
		} else if self.tab_of(pane).is_some() {
			self.detach(pane)
		} else {
			return false;
		};
		// A tile never owns tiles: the moved pane's hang off the same sheet.
		let Some(sheet) = self.tabs.iter_mut().find_map(|t| {
			let sheet = t.sheet_of_mut(owner)?;
			sheet.tiles.push(Tile { pane, size });
			sheet.tiles.extend(carried.iter().map(Tile::of));
			t.focus = owner;
			Some(owner)
		}) else {
			return false;
		};
		tracing::debug!(id = pane, sheet, "pane hung off a sheet");
		self.touch();
		true
	}

	/// Hangs new block `pane` (its id fresh) off the sheet `over` is or
	/// hangs off; the focus stays where it is. Its id, or `None` (the pane
	/// dropped) when `over` lies on no plane.
	pub(super) fn new_tile(&mut self, pane: Pane, over: u64) -> Option<u64> {
		let at = self.tabs.iter().position(|t| t.on_plane(over))?;
		let id = pane.id;
		let size = pip::default_size(&pane);
		self.panes.push(pane);
		let sheet = self.tabs[at].sheet_of_mut(over)?;
		sheet.tiles.push(Tile { pane: id, size });
		tracing::debug!(id, sheet = sheet.pane, "tile hung off a sheet");
		self.touch();
		Some(id)
	}

	/// Hangs a block showing `file` off sheet `sheet`, Markdown rendered
	/// (what hangs there is read before it is edited); the focus stays
	/// where it is. Its id; `None` when a tile of the sheet shows the file
	/// already, the file is on another host than the sheet, or `sheet` is
	/// no sheet.
	pub fn hang_file(&mut self, sheet: u64, file: FileRef) -> Option<u64> {
		let held = self.tabs.iter().find_map(|t| t.sheet(sheet))?;
		let shown = held.tiles.iter().any(|t| {
			self
				.pane(t.pane)
				.and_then(Pane::file)
				.is_some_and(|block| block.file == file)
		});
		if shown || hosts::host_of(sheet) != file.host {
			return None;
		}
		let id = self.id_on(file.host);
		self.created(id);
		self.new_tile(Pane::file_block(id, FileBlock::new(file, true)), sheet)
	}

	/// The tile pane `pane` is.
	pub fn tile(&self, pane: u64) -> Option<Tile> {
		self
			.tabs
			.iter()
			.flat_map(|t| &t.sheets)
			.flat_map(|s| &s.tiles)
			.find(|t| t.pane == pane)
			.copied()
	}

	/// Takes pane `pane` off tab `at`'s plane without ending it: a sheet,
	/// whose tiles come back as the pictures in picture they are off a
	/// plane (over `pane`, to travel with it), or a tile alone. The tab's
	/// focus, when it leaves with them, goes to the sheet a tile hung off,
	/// else to the Workplane. `None` when `pane` lies on no plane there.
	pub(super) fn lift(&mut self, at: usize, pane: u64) -> Option<Vec<Pip>> {
		let host = hosts::host_of(pane);
		let tab = &mut self.tabs[at];
		if let Some(i) = tab.sheets.iter().position(|s| s.pane == pane) {
			let sheet = tab.sheets.remove(i);
			if sheet.holds(tab.focus) {
				tab.focus = tab.root.leaves()[0];
			}
			let tiles = sheet
				.tiles
				.into_iter()
				.map(|tile| tile.float(pane, self.id_on(host)))
				.collect();
			return Some(tiles);
		}
		let sheet = tab.sheet_of_mut(pane)?;
		sheet.tiles.retain(|t| t.pane != pane);
		let owner = sheet.pane;
		if tab.focus == pane {
			tab.focus = owner;
		}
		Some(Vec::new())
	}

	/// Parts sheet `sheet` from `tiles`, what hung off it as it left tab
	/// `at`'s plane without them. The files its agent wrote for it
	/// ([`Pane::omp_local_dir`]) that nobody changed close: they stay where
	/// the agent keeps them and hang off the sheet again wherever it lies
	/// next. The others get a tab of their own ([`Self::strand`]).
	pub(super) fn part(&mut self, at: usize, sheet: u64, tiles: Vec<Pip>, why: &str) {
		#[cfg(desktop)]
		let mut tiles = tiles;
		#[cfg(desktop)]
		if let Some(dir) = self.pane(sheet).and_then(Pane::omp_local_dir) {
			let written: Vec<u64> = tiles
				.extract_if(.., |tile| {
					self
						.pane(tile.pane)
						.and_then(Pane::file)
						.is_some_and(|block| !block.dirty && block.file.path.starts_with(&dir))
				})
				.map(|tile| tile.pane)
				.collect();
			self.end(&written);
		}
		#[cfg(not(desktop))]
		let _ = sheet;
		self.strand(at, tiles, why);
	}

	/// Gives the pictures in picture `tiles`, which hung off a sheet that
	/// left tab `at`'s plane without them (it closed, or was parked), a tab
	/// of their own right after it: the front one lands as its pane and
	/// the others float over that, with a toast saying `why`. They are
	/// never lost with their sheet, as `PiPs` are not with the pane they
	/// float over.
	pub(super) fn strand(&mut self, at: usize, mut tiles: Vec<Pip>, why: &str) {
		if tiles.is_empty() {
			return;
		}
		let front = tiles.remove(0).pane;
		for tile in &mut tiles {
			tile.owner = front;
		}
		let space = self.tabs[at].space;
		let id = self.id_on(hosts::host_of(front));
		tracing::debug!(tab = id, front, "tiles of a sheet that left kept in a tab of their own");
		self
			.plugin
			.events
			.push(crate::plugins::Event::TabCreated { tab: id });
		self
			.tabs
			.insert(at + 1, Tab { pips: tiles, ..Tab::alone(id, space, front) });
		if self.nav.active > at {
			self.nav.active += 1;
		}
		let name = self.pane(front).map_or_default(Pane::label);
		self.out.toasts.push(Toast {
			level: stencil_kit::ToastLevel::Info,
			text:  stencil_i18n::tr!(
				"cli.session_pip.kept_as_a_block",
				name = stencil_i18n::Arg::display(&name),
			),
			sub:   String::from(why),
			pane:  Some(front),
		});
	}

	/// Moves sheet `pane` so its center lies at `at` on its plane (what
	/// hangs off it follows) and brings it to the front. False when `pane`
	/// is no sheet.
	pub fn move_sheet(&mut self, pane: u64, at: Vec2) -> bool {
		let raised = self.id_on(hosts::host_of(pane));
		let Some(sheet) = self
			.tabs
			.iter_mut()
			.flat_map(|t| &mut t.sheets)
			.find(|s| s.pane == pane)
		else {
			return false;
		};
		sheet.at = at;
		sheet.raised = raised;
		self.touch();
		true
	}

	/// Sizes the sheet or tile `pane` to `size`, within what each may
	/// measure ([`Sheet::resize`], [`Tile::fit`]): a sheet keeps its top
	/// left corner, a tile its place in its column. False, nothing changed,
	/// when `pane` lies on no plane or measures that already.
	pub fn resize_card(&mut self, pane: u64, size: Size) -> bool {
		let Some(sheet) = self.tabs.iter_mut().find_map(|t| t.sheet_of_mut(pane)) else {
			return false;
		};
		if sheet.pane == pane {
			let was = sheet.size;
			sheet.resize(size);
			if sheet.size == was {
				return false;
			}
		} else {
			let size = Tile::fit(size);
			let Some(tile) = sheet
				.tiles
				.iter_mut()
				.find(|t| t.pane == pane && t.size != size)
			else {
				return false;
			};
			tile.size = size;
		}
		self.touch();
		true
	}

	/// Brings the sheet pane `pane` is or hangs off to the front of its
	/// plane, unless it is there; whether it moved.
	pub(super) fn raise_sheet(&mut self, pane: u64) -> bool {
		let Some(at) = self.tabs.iter().position(|t| t.on_plane(pane)) else {
			return false;
		};
		let sheets = &self.tabs[at].sheets;
		let top = sheets.iter().map(|s| s.raised).max();
		if sheets.iter().find(|s| s.holds(pane)).map(|s| s.raised) == top {
			return false;
		}
		let raised = self.id_on(hosts::host_of(pane));
		if let Some(sheet) = self.tabs[at].sheet_of_mut(pane) {
			sheet.raised = raised;
		}
		true
	}

	/// Remembers where Workplane `id`'s view looks; the session changes
	/// only when the camera did.
	pub fn set_workplane_camera(&mut self, id: u64, camera: Cam) {
		let Some(block) = self.pane_mut(id).and_then(Pane::workplane_mut) else {
			return;
		};
		if block.camera != Some(camera) {
			block.camera = Some(camera);
			self.touch();
		}
	}

	/// The block on the active tab's plane that focus reaches going `dir`
	/// from the focused one: among a sheet and its tiles (a column on its
	/// right) the one that way, else the nearest sheet lying that way.
	/// `None` when the focused block lies on no plane, or nothing lies that
	/// way.
	pub(super) fn plane_neighbor(&self, dir: Dir) -> Option<u64> {
		let tab = self.tab()?;
		let here = tab.sheet_of(tab.focus)?;
		if let Some(i) = here.tiles.iter().position(|t| t.pane == tab.focus) {
			match dir {
				Dir::Left => return Some(here.pane),
				Dir::Up => return i.checked_sub(1).map(|i| here.tiles[i].pane),
				Dir::Down => return here.tiles.get(i + 1).map(|t| t.pane),
				Dir::Right => {},
			}
		} else if let (Dir::Right, Some(first)) = (dir, here.tiles.first()) {
			return Some(first.pane);
		}
		tab.sheets
			.iter()
			.filter(|s| s.pane != here.pane)
			.filter_map(|s| {
				let d = s.at - here.at;
				let (along, across) = match dir {
					Dir::Left => (-d.x, d.y),
					Dir::Right => (d.x, d.y),
					Dir::Up => (-d.y, d.x),
					Dir::Down => (d.y, d.x),
				};
				(along > 0.0 && across.abs() <= along).then(|| (s.pane, along + across.abs()))
			})
			.min_by(|a, b| a.1.total_cmp(&b.1))
			.map(|(pane, _)| pane)
	}

	/// Holds host `host`'s adopted structure to what a plane is: sheets lie
	/// only on a tab whose one leaf is a Workplane, and only blocks that
	/// can lie there ([`Self::can_lie`]). The others leave for a tab of
	/// their own right after it, with what hung off them ([`Self::strand`]);
	/// nothing is lost. Call it once every fullscreen block has its tab
	/// ([`Self::settle_fullscreen`]).
	pub(super) fn settle_workplanes(&mut self, host: hosts::HostId) {
		for at in (0..self.tabs.len()).rev() {
			let tab = &self.tabs[at];
			if hosts::host_of(tab.id) != host || tab.sheets.is_empty() {
				continue;
			}
			let plane =
				matches!(tab.root, Node::Leaf(id) if self.pane(id).is_some_and(Pane::is_workplane));
			let off: Vec<u64> = tab
				.sheets
				.iter()
				.filter(|s| !plane || !self.can_lie(s.pane))
				.map(|s| s.pane)
				.collect();
			let mut left = Vec::new();
			for pane in off {
				let Some(tiles) = self.lift(at, pane) else {
					continue;
				};
				// The sheet leaves ahead of what hung off it: the first to
				// leave lands as the new tab's pane ([`Self::strand`]).
				let size = self
					.pane(pane)
					.map_or(pip::TERMINAL_SIZE, pip::default_size);
				left.push(Tile { pane, size }.float(pane, self.id_on(host)));
				left.extend(tiles);
			}
			if !left.is_empty() {
				tracing::debug!(
					tab = self.tabs[at].id,
					count = left.len(),
					"sheets off a plane parted"
				);
				let why = stencil_i18n::tr!("cli.session_pip.another_window_left_them_in_no_tab");
				self.strand(at, left, &why);
			}
		}
	}

	/// Checks the plane invariant: sheets lie only on a tab whose one leaf
	/// is a Workplane.
	#[cfg(debug_assertions)]
	pub(super) fn check_workplanes(&self) {
		for tab in self.tabs.iter().filter(|t| !t.sheets.is_empty()) {
			debug_assert!(
				matches!(tab.root, Node::Leaf(id) if self.pane(id).is_some_and(Pane::is_workplane)),
				"tab {} holds sheets but no Workplane",
				tab.id
			);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		layout::{Axis, Corner, Place, sheet},
		session::{
			Arrange, Landing, Rest, TabGroup,
			attach::Structure,
			file::{Open, Where},
		},
		settings::{AgentPlacement, BlockKind, Settings},
	};

	const URL: &str = "https://example.com/";

	/// A session with a shell's tab, then a Workplane's, shown.
	fn session() -> (Session, u64, u64) {
		let mut s = Session::new(Settings::default(), PathBuf::from("/tmp"), true);
		let shell = s.focus_id().expect("the first tab's shell");
		let plane = s.new_workplane();
		(s, shell, plane)
	}

	/// A new agent sheet on `plane` at the default place.
	fn agent(s: &mut Session, plane: u64) -> u64 {
		s.dispatch(plane, None, PathBuf::from("/tmp"), Some(String::from("omp")))
			.expect("a sheet")
	}

	/// The Workplane's tab.
	fn tab(s: &Session, plane: u64) -> &Tab {
		&s.tabs[s.tab_of(plane).expect("its tab")]
	}

	/// The panes hanging off sheet `pane`.
	fn tiles(s: &Session, pane: u64) -> Vec<u64> {
		s.tabs
			.iter()
			.find_map(|t| t.sheet(pane))
			.map_or_default(|sheet| sheet.tiles.iter().map(|t| t.pane).collect())
	}

	#[test]
	fn dispatched_agents_lie_on_the_plane_clear_of_each_other_and_keep_it_whole() {
		let (mut s, _, plane) = session();
		let at = Vec2::new(40.0, -20.0);
		let first = s
			.dispatch(plane, Some(at), PathBuf::from("/work"), Some(String::from("omp")))
			.expect("a sheet");
		let second = s
			.dispatch(plane, Some(at), PathBuf::from("/work"), Some(String::from("omp")))
			.expect("a sheet");
		let tab = tab(&s, plane);
		assert!(tab.holds_only(plane), "the Workplane stays its tab's only leaf");
		assert_eq!(tab.blocks(), [plane, first, second]);
		assert_eq!(tab.sheet(first).map(|sheet| sheet.at), Some(at));
		let (a, b) = (tab.sheet(first).expect("first"), tab.sheet(second).expect("second"));
		let (fa, fb) = (a.frame(), b.frame());
		assert!(
			fa.right() <= fb.x || fb.right() <= fa.x || fa.bottom() <= fb.y || fb.bottom() <= fa.y,
			"the second landed on the first"
		);
		assert!(a.raised < b.raised, "the newest lies in front");
		assert_eq!((tab.focus, tab.focused_leaf()), (second, plane));
		assert_eq!(s.workplane_of(first), Some(plane));
		assert_eq!(s.pane(first).map(|p| p.dir.path.clone()), Some(PathBuf::from("/work")));
		assert!(
			s.dispatch(first, None, PathBuf::from("/tmp"), None)
				.is_none(),
			"a sheet is no plane"
		);
	}

	#[test]
	fn an_agent_block_opened_on_a_plane_becomes_a_sheet_and_other_blocks_get_tabs() {
		let (mut s, _, plane) = session();
		s.new_block(BlockKind::Agent);
		let first = s.focus_id().expect("the agent");
		assert_eq!(tab(&s, plane).sheets.len(), 1);
		// From a focused sheet too, beside it.
		s.new_block(BlockKind::Agent);
		let second = s.focus_id().expect("the second agent");
		let tab = tab(&s, plane);
		let (a, b) = (tab.sheet(first).expect("first"), tab.sheet(second).expect("second"));
		assert!(b.at.x > a.at.x && (b.at.y - a.at.y).abs() < 1.0, "it lies beside the focused one");
		// A shell, and an agent asked into a tab, open tabs of their own.
		s.new_block(BlockKind::Shell);
		let shell = s.focus_id().expect("the shell");
		assert!(!s.on_plane(shell) && s.tab_of(shell) != s.tab_of(plane));
		s.focus(second);
		let apart =
			s.new_agent(PathBuf::from("/tmp"), String::from("omp"), Some(AgentPlacement::NewTab));
		assert!(!s.on_plane(apart) && s.tab_of(apart) != s.tab_of(plane));
		assert_eq!(self::tab(&s, plane).sheets.len(), 2);
	}

	#[test]
	fn closing_a_sheet_leaves_the_plane_and_closing_the_plane_ends_its_sheets() {
		let (mut s, shell, plane) = session();
		let (first, second) = (agent(&mut s, plane), agent(&mut s, plane));
		s.close_pane(second);
		assert!(s.pane(second).is_none() && s.pane(first).is_some());
		assert_eq!((tab(&s, plane).blocks(), tab(&s, plane).focus), (vec![plane, first], plane));
		s.close_pane(plane);
		assert!(s.pane(plane).is_none() && s.pane(first).is_none(), "its sheets end with it");
		assert_eq!(s.tabs.len(), 1);
		assert!(s.pane(shell).is_some());
		// Reopening the tab brings the plane back with a sheet on it.
		assert!(s.reopen_closed_tab(None));
		let back = s.tab().expect("the reopened tab");
		let plane = back.root.leaves()[0];
		assert!(s.pane(plane).is_some_and(Pane::is_workplane));
		assert_eq!(back.sheets.len(), 1);
		assert!(s.can_lie(back.sheets[0].pane));
	}

	#[test]
	fn terminal_blocks_move_onto_the_plane_and_back_out() {
		let (mut s, shell, plane) = session();
		let at = s.tab_of(plane).expect("its tab");
		// A block of another tab, moved into the Workplane's tab.
		assert!(s.move_pane_to_tab(shell, at));
		let tab = tab(&s, plane);
		assert!(tab.sheet(shell).is_some() && tab.holds_only(plane));
		assert_eq!(s.tabs.len(), 1, "the tab it left alone closed");
		assert!(
			!s.move_pane(shell, plane, Place::Edge(crate::layout::Dir::Left)),
			"it lies there already"
		);
		// Only terminal blocks lie on a plane.
		let web = s.new_browser(URL, Where::Tab);
		assert!(!s.move_pane(web, plane, Place::Swap));
		assert!(!s.on_plane(web));
		// Out into a tab of its own, and parked from the plane.
		assert!(s.move_pane_to_new_tab(shell));
		assert!(
			!s.on_plane(shell)
				&& s
					.tab_of(shell)
					.is_some_and(|at| s.tabs[at].holds_only(shell))
		);
		assert!(s.lay(shell, plane, Some(Vec2::new(900.0, 0.0))));
		assert!(s.park_pane(shell));
		assert!(s.parked(shell) && !s.on_plane(shell));
		// A parked card dropped on the plane lies there.
		assert!(s.move_pane(shell, plane, Place::Edge(crate::layout::Dir::Right)));
		assert!(!s.parked(shell) && s.is_sheet(shell));
	}

	#[test]
	fn what_would_float_over_a_sheet_hangs_off_it_and_floats_again_off_the_plane() {
		let (mut s, _, plane) = session();
		let sheet = agent(&mut s, plane);
		// Opened floating with the sheet focused: a tile, in no tab of its
		// own and no picture in picture.
		let page = s.new_browser(URL, Where::Pip);
		assert_eq!(tiles(&s, sheet), [page]);
		assert!(!s.is_pip(page) && s.tab_of(page) == s.tab_of(plane));
		assert_eq!(s.focus_id(), Some(page));
		// Opened floating from the tile: off the same sheet.
		let second = s.new_browser(URL, Where::Pip);
		assert_eq!(tiles(&s, sheet), [page, second]);
		assert!(tab(&s, plane).holds_only(plane));
		// With the Workplane itself focused nothing floats: a tab.
		s.focus(plane);
		let apart = s.new_browser(URL, Where::Pip);
		assert!(!s.on_plane(apart) && s.tab_of(apart) != s.tab_of(plane));
		// The sheet leaves for a tab of its own: its tiles float over it.
		assert!(s.move_pane_to_new_tab(sheet));
		let own = &s.tabs[s.tab_of(sheet).expect("its tab")];
		assert_eq!(own.root, Node::Leaf(sheet));
		assert_eq!(
			own.pips
				.iter()
				.map(|p| (p.pane, p.owner))
				.collect::<Vec<_>>(),
			[(page, sheet), (second, sheet)]
		);
		// Back on the plane they hang off it again.
		assert!(s.lay(sheet, plane, None));
		assert_eq!(tiles(&s, sheet), [page, second]);
		assert!(s.tabs.iter().all(|t| t.pips.is_empty()));
	}

	#[test]
	fn a_page_asked_for_floating_hangs_off_the_focused_sheet_or_opens_nowhere() {
		let (mut s, _, plane) = session();
		let sheet = agent(&mut s, plane);
		let page = s.new_browser_pip(URL).expect("hangs off the sheet");
		assert_eq!((tiles(&s, sheet), s.focus_id()), (vec![page], Some(page)));
		// From the tile: off its sheet too.
		let second = s.new_browser_pip(URL).expect("hangs off the tile's sheet");
		assert_eq!(tiles(&s, sheet), [page, second]);
		// The bare plane has nothing to hang it off.
		s.focus(plane);
		let before = s.panes.len();
		assert_eq!(s.new_browser_pip(URL), None);
		assert_eq!(s.panes.len(), before);
	}

	#[test]
	fn a_file_hangs_off_its_sheet_once_and_leaves_the_focus_alone() {
		let (mut s, _, plane) = session();
		let (sheet, other) = (agent(&mut s, plane), agent(&mut s, plane));
		let plan = FileRef::local("/tmp/session/local/plan.md");
		let tile = s.hang_file(sheet, plan.clone()).expect("hangs");
		assert_eq!((tiles(&s, sheet), tiles(&s, other)), (vec![tile], vec![]));
		assert_eq!(s.focus_id(), Some(other), "the agent used last keeps the keys");
		let block = s.pane(tile).and_then(Pane::file).expect("a file block");
		assert_eq!((&block.file, block.mode), (&plan, stencil_code::Mode::Rendered));
		// Shown there already: not twice, though another sheet may show it too.
		assert_eq!(s.hang_file(sheet, plan.clone()), None);
		assert!(s.hang_file(other, plan).is_some());
		// Nothing hangs off what is no sheet: a tile, the plane, a pane
		// elsewhere.
		let before = s.panes.len();
		for no_sheet in [tile, plane] {
			assert_eq!(s.hang_file(no_sheet, FileRef::local("/tmp/session/local/notes.md")), None);
		}
		assert_eq!(s.panes.len(), before);
	}

	#[test]
	fn cards_resize_within_their_limits_and_come_back_from_the_structure_as_sized() {
		let (mut s, _, plane) = session();
		let sheet = agent(&mut s, plane);
		let page = s.new_browser(URL, Where::Pip);
		let corner = tab(&s, plane).sheets[0].frame().origin();
		assert!(s.resize_card(sheet, Size::new(900.0, 420.0)));
		assert!(!s.resize_card(sheet, Size::new(900.0, 420.0)), "as it is: nothing changed");
		assert!(s.resize_card(page, Size::new(10.0, 400.0)));
		let held = &tab(&s, plane).sheets[0];
		assert_eq!((held.frame().origin(), held.size), (corner, Size::new(900.0, 420.0)));
		assert_eq!(held.tiles[0].size, Size::new(layout::MIN_SIZE.w, 400.0));
		let sized = (held.size, held.tiles[0].size);
		// Neither the plane nor a pane off it is a card.
		let shell = s.tabs[0].root.leaves()[0];
		assert!(!s.resize_card(plane, Size::new(700.0, 500.0)));
		assert!(!s.resize_card(shell, Size::new(700.0, 500.0)));
		// Another window adopting the structure sees the cards as sized.
		let structure = s.structure(hosts::LOCAL);
		let json = serde_json::to_string(&structure).expect("json");
		let back: Structure = serde_json::from_str(&json).expect("read back");
		let kept = back
			.tabs
			.iter()
			.find_map(|t| t.sheets.first())
			.expect("the sheet");
		assert_eq!((kept.size, kept.tiles[0].size), sized);
	}

	#[test]
	fn a_file_opened_on_a_side_of_a_card_hangs_off_its_sheet() {
		let (mut s, _, plane) = session();
		let sheet = agent(&mut s, plane);
		let open = |s: &mut Session, path: &str, on: u64| {
			s.open_file(&Open::new(FileRef::local(path), Where::Split(on, Dir::Right)))
				.expect("this machine is attached")
				.id
		};
		let first = open(&mut s, "/tmp/a.rs", sheet);
		// On a side of a tile too: it has no sheet of its own.
		let second = open(&mut s, "/tmp/b.rs", first);
		assert_eq!(tiles(&s, sheet), [first, second]);
		assert_eq!((s.focus_id(), s.tabs.len()), (Some(second), 2), "no tab of its own");
	}

	#[test]
	fn a_block_landing_over_the_focused_pane_hangs_off_its_sheet_or_floats_over_a_split() {
		let (mut s, shell, plane) = session();
		let sheet = agent(&mut s, plane);
		s.nav.landing = Landing::Over;
		s.new_block(BlockKind::Shell);
		let tile = s.focus_id().expect("the shell");
		assert_eq!(tiles(&s, sheet), [tile]);
		// Over the bare plane nothing floats: a tab of its own, as ever.
		s.focus(plane);
		s.new_block(BlockKind::Shell);
		let apart = s.focus_id().expect("the second shell");
		assert!(!s.on_plane(apart) && s.tab_of(apart) != s.tab_of(plane));
		// Over a split's pane it is a picture in picture.
		s.focus(shell);
		s.new_block(BlockKind::Shell);
		let pip = s.focus_id().expect("the third shell");
		s.nav.landing = Landing::Beside;
		assert_eq!(s.pip(pip).map(|p| p.owner), Some(shell));
	}

	#[cfg(desktop)]
	#[test]
	fn what_its_agent_wrote_closes_with_a_sheet_unless_it_was_changed() {
		let (mut s, _, plane) = session();
		let sheet = agent(&mut s, plane);
		s.pane_mut(sheet)
			.expect("the sheet")
			.agent
			.listed_omp_session = Some(String::from("/omp/sessions/w/1_ab.jsonl"));
		let hang =
			|s: &mut Session, path: &str| s.hang_file(sheet, FileRef::local(path)).expect("hangs");
		let plan = hang(&mut s, "/omp/sessions/w/1_ab/local/plan.md");
		let edited = hang(&mut s, "/omp/sessions/w/1_ab/local/notes.md");
		let other = hang(&mut s, "/work/README.md");
		s.set_file_dirty(edited, true);
		let tabs = s.tabs.len();
		s.close_pane(sheet);
		assert!(s.pane(plan).is_none(), "the agent's own file closed with it");
		// What the user changed, and what the agent did not write, are kept.
		assert_eq!(s.tabs.len(), tabs + 1);
		let kept = s.tabs[s.tab_of(edited).expect("its tab")].blocks();
		assert_eq!(kept, [edited, other]);
		assert!(tab(&s, plane).sheets.is_empty());
	}

	#[test]
	fn tiles_outlive_their_sheet_in_a_tab_of_their_own_and_close_alone() {
		let (mut s, _, plane) = session();
		let sheet = agent(&mut s, plane);
		let page = s.new_browser(URL, Where::Pip);
		s.focus(sheet);
		let file = s.new_browser(URL, Where::Pip);
		s.close_pane(file);
		assert_eq!(tiles(&s, sheet), [page]);
		assert_eq!(tab(&s, plane).focus, sheet, "a closed tile gives focus to its sheet");
		let at = s.tab_of(plane).expect("its tab");
		s.close_pane(sheet);
		assert!(
			s.pane(sheet).is_none() && s.pane(page).is_some(),
			"closing a sheet never ends a tile"
		);
		assert_eq!(s.tab_of(page), Some(at + 1));
		assert!(s.tabs[at + 1].holds_only(page) && tab(&s, plane).sheets.is_empty());
	}

	#[test]
	fn a_pane_floated_onto_a_sheet_hangs_off_it() {
		let (mut s, shell, plane) = session();
		let sheet = agent(&mut s, plane);
		assert!(s.move_pane(shell, sheet, Place::Float(Corner::TopLeft)));
		assert_eq!(tiles(&s, sheet), [shell]);
		assert_eq!(tab(&s, plane).focus, sheet);
		assert!(!s.move_pane(shell, sheet, Place::Float(Corner::TopLeft)), "it hangs there already");
		// A tile dropped on the plane becomes a sheet of its own.
		assert!(s.move_pane(shell, plane, Place::Edge(crate::layout::Dir::Right)));
		assert!(s.is_sheet(shell) && tiles(&s, sheet).is_empty());
		// The Workplane itself hangs off nothing.
		let other = s.new_workplane();
		assert!(!s.move_pane(other, sheet, Place::Float(Corner::TopLeft)));
	}

	#[test]
	fn focus_moves_between_sheets_and_their_tiles_by_where_they_lie() {
		let (mut s, _, plane) = session();
		let cwd = || PathBuf::from("/tmp");
		let left = s
			.dispatch(plane, Some(Vec2::ZERO), cwd(), None)
			.expect("a sheet");
		let right = s
			.dispatch(plane, Some(Vec2::new(2000.0, 60.0)), cwd(), None)
			.expect("a sheet");
		let below = s
			.dispatch(plane, Some(Vec2::new(-40.0, 1500.0)), cwd(), None)
			.expect("a sheet");
		s.focus(left);
		let page = s.new_browser(URL, Where::Pip);
		s.focus(left);
		let steps = [
			(Dir::Right, page),
			(Dir::Right, right),
			(Dir::Left, left),
			(Dir::Down, below),
			(Dir::Up, left),
		];
		for (dir, to) in steps {
			assert!(s.focus_dir(dir), "{dir:?}");
			assert_eq!(s.focus_id(), Some(to), "{dir:?}");
		}
		assert!(!s.focus_dir(Dir::Up), "nothing lies above");
		assert_eq!(s.focus_id(), Some(left));
		// The sheet focused last lies in front.
		let tab = tab(&s, plane);
		let front = tab
			.sheets
			.iter()
			.max_by_key(|sheet| sheet.raised)
			.map(|sheet| sheet.pane);
		assert_eq!(front, Some(left));
	}

	#[test]
	fn the_plane_comes_back_from_the_structure_with_its_sheets_tiles_and_view() {
		let (mut s, _, plane) = session();
		let sheet = s
			.dispatch(plane, Some(Vec2::new(120.0, 80.0)), PathBuf::from("/tmp"), None)
			.expect("a sheet");
		let page = s.new_browser(URL, Where::Pip);
		let camera = Cam { x: 100.0, y: 50.0, k: 0.5 };
		s.set_workplane_camera(plane, camera);
		let version = s.version;
		s.set_workplane_camera(plane, camera);
		assert_eq!(s.version, version, "an unchanged camera changes nothing");
		let json = serde_json::to_string(&s.structure(hosts::LOCAL)).expect("structure serializes");
		let back: Structure = serde_json::from_str(&json).expect("structure parses");
		let saved = back
			.tabs
			.iter()
			.find(|t| t.root == Node::Leaf(hosts::native(plane)))
			.expect("its tab");
		assert_eq!(saved.sheets.len(), 1);
		let kept = &saved.sheets[0];
		assert_eq!(
			(kept.pane, kept.at, kept.tiles.iter().map(|t| t.pane).collect::<Vec<_>>()),
			(hosts::native(sheet), Vec2::new(120.0, 80.0), vec![hosts::native(page)])
		);
		let pane = back
			.panes
			.iter()
			.find(|p| p.id == hosts::native(plane))
			.expect("its pane")
			.pane(hosts::LOCAL, plane);
		assert_eq!(pane.workplane().and_then(|b| b.camera), Some(camera));
		// Tabs without sheets write none, so they read the same everywhere.
		assert_eq!(json.matches(r#""sheets":"#).count(), 1);
	}

	#[test]
	fn an_adopted_structure_keeps_sheets_only_where_they_can_lie() {
		// Another client put a page on the plane as a sheet, and sheets on
		// a shell's tab: each leaves for a tab of its own.
		let (mut s, shell, plane) = session();
		let sheet = agent(&mut s, plane);
		let web = s.new_browser(URL, Where::Tab);
		s.tabs.retain(|t| !t.holds(web));
		let at = s.tab_of(plane).expect("its tab");
		s.nav.active = at;
		s.tabs[at]
			.sheets
			.push(Sheet::new(web, Vec2::new(3000.0, 0.0), web));
		s.settle_workplanes(hosts::LOCAL);
		assert_eq!(tab(&s, plane).plane_panes().collect::<Vec<_>>(), [sheet]);
		assert!(s.tabs[at + 1].holds_only(web));

		let moved = s.tabs[at].sheets.pop().expect("the sheet");
		let home = s.tab_of(shell).expect("the shell's tab");
		s.tabs[home].sheets.push(moved);
		s.settle_workplanes(hosts::LOCAL);
		assert!(s.tabs.iter().all(|t| t.sheets.is_empty()));
		assert!(
			s.tab_of(sheet)
				.is_some_and(|at| s.tabs[at].holds_only(sheet))
		);
		assert!(s.tabs[home].holds_only(shell));
	}

	#[test]
	fn arranging_leaves_sheets_on_their_plane_unless_a_group_names_them() {
		let (mut s, shell, plane) = session();
		let sheet = agent(&mut s, plane);
		let page = s.new_browser(URL, Where::Pip);
		let other = agent(&mut s, plane);
		s.arrange(&Arrange { rest: Rest::Last, ..Arrange::default() })
			.expect("arranges");
		assert_eq!(tab(&s, plane).blocks(), [plane, sheet, page, other]);
		// A named sheet leaves the plane, and what hangs off it with it.
		let grouped = Arrange {
			tabs: vec![TabGroup { blocks: vec![shell, sheet], ..TabGroup::default() }],
			..Arrange::default()
		};
		s.arrange(&grouped).expect("arranges");
		let joined = &s.tabs[s.tab_of(shell).expect("the shell's tab")];
		assert_eq!(joined.blocks(), [shell, sheet, page]);
		assert_eq!(tab(&s, plane).blocks(), [plane, other]);
		// The Workplane goes nowhere without its tab.
		s.new_tab_in(PathBuf::from("/tmp"));
		let apart = s.focus_id().expect("the new tab's block");
		let stolen = Arrange {
			tabs: vec![TabGroup {
				tab: s.tabs.iter().find(|t| t.holds(apart)).map(|t| t.id),
				blocks: vec![plane],
				..TabGroup::default()
			}],
			..Arrange::default()
		};
		assert!(s.arrange(&stolen).is_err());
		assert!(tab(&s, plane).sheet(other).is_some());
	}

	#[test]
	fn a_split_never_reaches_the_plane() {
		let (mut s, _, plane) = session();
		let sheet = agent(&mut s, plane);
		s.split(Axis::Row);
		let new = s.focus_id().expect("the new block");
		assert!(!s.on_plane(new) && s.tab_of(new) != s.tab_of(plane));
		assert!(tab(&s, plane).holds_only(plane) && s.is_sheet(sheet));
		assert_eq!(sheet::bounds(&tab(&s, plane).sheets).map(|b| b.w), Some(sheet::SIZE.w));
	}
}
