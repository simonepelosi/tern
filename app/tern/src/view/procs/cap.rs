//! The `procs` capability a task-manager block's Luau renderer (`ui.luau`) and
//! plugins are granted (`ui.cap`), on whichever side runs the VM: a native/iOS
//! window grants its own, and the daemon grants one per browser view over a
//! lease on its sampler ([`Hosted`], `daemon/server/bundled.rs`;
//! [`stencil_procs::Hub`]).
//!
//! `request("snapshot")` delivers the raw [`Snapshot`], meter history, note,
//! and window settings. `ui.luau` owns sorting, filtering, folding, selection,
//! column/detail formatting, and command routing, and posts the ordered rows
//! back packed in one string (`call("sync", { rows })`, [`ViewRow::parse`])
//! so the windowed `vlist` (`Table`) pages only visible rows cleanly.

#[cfg(all(native, windows))]
use std::path::Path;
use std::{
	cell::RefCell,
	collections::{HashMap, HashSet, VecDeque},
	path::PathBuf,
	rc::{Rc, Weak},
	sync::Arc,
};

use serde_json::{Map, Value as Json, json};
use stencil_i18n::tr;
use stencil_procs::{Proc, Snapshot, State};
use tern_plugins::replica::cap::{Access, Capability, Reply, Signal, View as Rows};

use super::{HISTORY, INTERVALS, table};
use crate::{
	program::Program,
	session::procs::{Column, ProcsBlock},
};

/// What the window says about a block that its renderer shows: the session's
/// arrangement, the sampling, the shell, and a Back it pressed.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Settings {
	/// The block's sort and tree, as the session keeps them.
	pub block:         ProcsBlock,
	/// Sampling paused by hand.
	pub paused:        bool,
	/// The update interval ([`INTERVALS`] index).
	pub interval:      usize,
	/// The block shows in sight: its machine is sampled.
	pub run:           bool,
	/// The phone shell shows.
	pub phone:         bool,
	/// Its processes can be profiled.
	pub profile:       bool,
	/// Whether processes can be stopped/continued on this host.
	pub stoppable:     bool,
	/// Rows a page of the table holds (⇞⇟).
	pub page_rows:     usize,
	/// Bumped by each Back the window pressed over a process page.
	pub pops:          u64,
	/// The filter the window set last (`procs filter ...`), and how many it set.
	pub filter:        (u64, String),
	/// The window copies the selected rows itself; otherwise the renderer takes
	/// ⌘C.
	pub window_copies: bool,
}

impl Settings {
	/// Settings as a renderer passed them on (`ui.cap.call("procs",
	/// "settings", …)`): Luau numbers arrive as floats, unknown fields are
	/// ignored, missing ones default.
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "counters, an index and a row count, clamped at zero"
	)]
	pub fn from_json(v: &Json) -> Self {
		let n = |k: &str| {
			v.get(k)
				.and_then(Json::as_f64)
				.map_or(0, |f| f.max(0.0) as u64)
		};
		let b = |k: &str| v.get(k).and_then(Json::as_bool).unwrap_or_default();
		let block = v
			.get("block")
			.map_or_else(ProcsBlock::default, |block| ProcsBlock {
				sort:       block
					.get("sort")
					.and_then(Json::as_str)
					.and_then(|c| Column::ALL.into_iter().find(|k| k.code() == c))
					.unwrap_or_default(),
				descending: block
					.get("descending")
					.and_then(Json::as_bool)
					.unwrap_or_default(),
				tree:       block
					.get("tree")
					.and_then(Json::as_bool)
					.unwrap_or_default(),
			});
		let filter = v
			.get("filter")
			.and_then(Json::as_array)
			.map_or_default(|f| {
				let count = f
					.first()
					.and_then(Json::as_f64)
					.map_or(0, |c| c.max(0.0) as u64);
				let text = f.get(1).and_then(Json::as_str).unwrap_or_default();
				(count, text.to_owned())
			});
		Self {
			block,
			paused: b("paused"),
			interval: (n("interval") as usize).min(INTERVALS.len() - 1),
			run: b("run"),
			phone: b("phone"),
			profile: b("profile"),
			stoppable: v
				.get("stoppable")
				.and_then(Json::as_bool)
				.unwrap_or(!cfg!(windows)),
			page_rows: n("page_rows") as usize,
			pops: n("pops"),
			filter,
			window_copies: b("window_copies"),
		}
	}
}

/// Wire name of a process state.
const fn state_code(state: State) -> &'static str {
	match state {
		State::Running => "running",
		State::Sleeping => "sleeping",
		State::Idle => "idle",
		State::Stopped => "stopped",
		State::Zombie => "zombie",
		State::Other => "other",
	}
}

/// One ordered row in `Table`, either synced from `ui.luau` or arranged for a
/// standalone plugin handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewRow {
	pub pid:     u32,
	pub depth:   u16,
	pub kids:    bool,
	pub helpers: u32,
	pub shut:    bool,
	pub context: bool,
	pub on:      bool,
	pub cur:     bool,
	pub stamp:   u64,
}

impl ViewRow {
	/// A row as `ui.luau` packs it for `sync`: `pid:depth:helpers:flags`, the
	/// flags kids 1, shut 2, context 4, on 8 and cur 16.
	fn parse(packed: &str) -> Option<Self> {
		let mut fields = packed.split(':');
		let mut next = || fields.next()?.parse::<u32>().ok();
		let (pid, depth, helpers, flags) = (next()?, next()?, next()?, next()?);
		Some(Self {
			pid,
			depth: u16::try_from(depth).ok()?,
			kids: flags & 1 != 0,
			helpers,
			shut: flags & 2 != 0,
			context: flags & 4 != 0,
			on: flags & 8 != 0,
			cur: flags & 16 != 0,
			stamp: 0,
		})
	}

	fn signature(&self) -> (u16, bool, u32, bool, bool, bool, bool) {
		(self.depth, self.kids, self.helpers, self.shut, self.context, self.on, self.cur)
	}
}

/// What a block's renderer and its host share: the raw snapshot, meter history,
/// settings, and the ordered `vlist` index.
pub struct Shared {
	/// Latest machine sample (`None` until first sample).
	pub snap:          Option<Arc<Snapshot>>,
	/// Index from pid to slot inside `snap.procs`.
	by_pid:            HashMap<u32, usize>,
	/// Maximum memory used by any process in `snap` (for memory bar ratios).
	max_memory:        u64,
	/// Ordered rows rendered by `Table` (`ui.vlist`).
	rows:              Vec<ViewRow>,
	/// Lookup from pid to row index in `rows`.
	row_of:            HashMap<u32, usize>,
	/// Standalone plugin filter (empty for `ui.luau` blocks).
	standalone_filter: Option<String>,
	/// The window's settings for the block.
	pub settings:      Settings,
	/// Tern's own process among the rows, when they are this machine's.
	pub own:           Option<u32>,
	/// The machine's last [`HISTORY`] CPU, GPU and memory shares (0–1).
	pub history:       VecDeque<[f32; 3]>,
	/// Why there are no processes to show.
	pub note:          Option<String>,
	/// Bumped whenever the snapshot or settings changed.
	pub revision:      u64,
	/// Bumped whenever `rows` or their stamps changed (`Table::revision`).
	pub view_revision: u64,
	/// Next per-row change stamp.
	next_stamp:        u64,
	/// Sample sequence whose metrics were stamped into `rows`.
	stamped_seq:       Option<u64>,
	/// The host's wake.
	pub wake:          stencil_thread::Wake,
	/// Granted instance icon tokens (`exe -> "app-N"`).
	app_icons:         HashMap<PathBuf, String>,
	/// Bumped whenever `app_icons` changes so `refresh()` republishes snapshots.
	icon_version:      u64,
	/// Last snapshot + settings signature so `refresh()` only bumps on real
	/// change.
	last_sig:          Option<(Option<u64>, Option<String>, Settings, u64)>,
}

impl Shared {
	/// A block's empty model.
	pub fn new(settings: Settings, own: Option<u32>) -> Self {
		Self {
			snap: None,
			by_pid: HashMap::new(),
			max_memory: 0,
			rows: Vec::new(),
			row_of: HashMap::new(),
			standalone_filter: None,
			settings,
			own,
			history: VecDeque::new(),
			note: None,
			revision: 0,
			view_revision: 0,
			next_stamp: 1,
			stamped_seq: None,
			wake: stencil_thread::Wake::Noop,
			app_icons: HashMap::new(),
			icon_version: 0,
			last_sig: None,
		}
	}

	/// Current view and snapshot revisions for change detection.
	pub fn revisions(&self) -> (u64, u64) {
		(self.view_revision, self.revision)
	}

	/// Takes the window's settings; bumps `revision` if anything changed.
	pub fn apply(&mut self, settings: Settings) {
		if self.settings != settings {
			self.settings = settings;
			if self.standalone_filter.is_some() {
				self.arrange_standalone();
			}
			self.refresh();
		}
	}

	/// Takes the machine's latest sample (`None`: none yet, or source changed).
	pub fn sample(&mut self, snap: Option<&Arc<Snapshot>>) {
		let Some(snap) = snap else {
			if self.snap.is_some() {
				self.snap = None;
				self.by_pid.clear();
				self.max_memory = 0;
				self.rows.clear();
				self.row_of.clear();
				self.history.clear();
				self.view_revision = self.view_revision.wrapping_add(1);
				self.refresh();
			}
			return;
		};
		let prev_seq = self.snap.as_ref().map(|s| s.seq);
		if prev_seq != Some(snap.seq) {
			let t = &snap.totals;
			let memory = if t.memory_total == 0 {
				0.0
			} else {
				#[expect(clippy::cast_precision_loss, reason = "a meter's share")]
				let share = t.memory_used as f32 / t.memory_total as f32;
				share
			};
			if self.history.len() == HISTORY {
				self.history.pop_front();
			}
			self
				.history
				.push_back([t.cpu / 100.0, t.gpu.unwrap_or(0.0) / 100.0, memory]);
			self.snap = Some(Arc::clone(snap));
			self.by_pid.clear();
			self.max_memory = 0;
			for (i, p) in snap.procs.iter().enumerate() {
				self.by_pid.insert(p.pid, i);
				self.max_memory = self.max_memory.max(p.memory);
			}
			if self.standalone_filter.is_some() {
				self.arrange_standalone();
			} else {
				// Re-stamp existing rows so visible cells pick up the new metrics.
				self.stamped_seq = Some(snap.seq);
				self.next_stamp = self.next_stamp.wrapping_add(1);
				let stamp = self.next_stamp;
				for row in &mut self.rows {
					row.stamp = stamp;
				}
				self.rows.retain(|r| self.by_pid.contains_key(&r.pid));
				self.rebuild_row_index();
				self.view_revision = self.view_revision.wrapping_add(1);
			}
			self.refresh();
		}
	}

	/// Marks snapshot revision bumped if snapshot seq, note, settings, or
	/// granted app icons changed.
	pub fn refresh(&mut self) -> bool {
		let sig = (
			self.snap.as_ref().map(|s| s.seq),
			self.note.clone(),
			self.settings.clone(),
			self.icon_version,
		);
		if self.last_sig.as_ref() == Some(&sig) {
			return false;
		}
		self.last_sig = Some(sig);
		self.revision += 1;
		true
	}

	/// Records a canvas-granted icon `token` for executable `exe`.
	#[cfg(all(native, windows))]
	pub fn set_app_icon(&mut self, exe: PathBuf, token: String) -> bool {
		if self
			.app_icons
			.get(&exe)
			.is_some_and(|existing| existing == &token)
		{
			return false;
		}
		self.app_icons.insert(exe.clone(), token);
		self.icon_version = self.icon_version.wrapping_add(1);
		self.restamp_matching_exe(&exe);
		self.refresh();
		true
	}

	/// Drops a revoked or evicted icon token for executable `exe`.
	#[cfg(all(native, windows))]
	pub fn remove_app_icon(&mut self, exe: &Path) -> bool {
		if self.app_icons.remove(exe).is_none() {
			return false;
		}
		self.icon_version = self.icon_version.wrapping_add(1);
		self.restamp_matching_exe(exe);
		self.refresh();
		true
	}

	/// Drops granted app icon tokens before a renderer remount starts fresh.
	#[cfg(all(native, windows))]
	pub fn clear_app_icons(&mut self) {
		if self.app_icons.is_empty() {
			return;
		}
		self.app_icons.clear();
		self.icon_version = self.icon_version.wrapping_add(1);
		if !self.rows.is_empty() {
			self.next_stamp = self.next_stamp.wrapping_add(1);
			let stamp = self.next_stamp;
			for row in &mut self.rows {
				row.stamp = stamp;
			}
			self.view_revision = self.view_revision.wrapping_add(1);
		}
		self.refresh();
	}

	#[cfg(all(native, windows))]
	fn restamp_matching_exe(&mut self, target_exe: &Path) {
		let Some(snap) = &self.snap else {
			return;
		};
		let mut changed = false;
		for row in &mut self.rows {
			if self
				.by_pid
				.get(&row.pid)
				.and_then(|&i| snap.procs.get(i))
				.and_then(|p| p.exe.as_deref())
				.is_some_and(|exe| exe == target_exe)
			{
				self.next_stamp = self.next_stamp.wrapping_add(1);
				row.stamp = self.next_stamp;
				changed = true;
			}
		}
		if changed {
			self.view_revision = self.view_revision.wrapping_add(1);
		}
	}

	/// Arranges `rows` directly for standalone third-party plugin handles.
	fn arrange_standalone(&mut self) {
		let Some(snap) = &self.snap else {
			self.rows.clear();
			self.row_of.clear();
			return;
		};
		let filter = self.standalone_filter.as_deref().unwrap_or("");
		let arranged = table::arrange(&snap.procs, self.settings.block, filter, &HashSet::new());
		self.next_stamp = self.next_stamp.wrapping_add(1);
		let stamp = self.next_stamp;
		self.rows = arranged
			.into_iter()
			.map(|r| ViewRow {
				pid: snap.procs[r.at].pid,
				depth: r.depth,
				kids: r.kids,
				helpers: r.helpers,
				shut: false,
				context: r.context,
				on: false,
				cur: false,
				stamp,
			})
			.collect();
		self.rebuild_row_index();
		self.view_revision = self.view_revision.wrapping_add(1);
	}

	fn rebuild_row_index(&mut self) {
		self.row_of.clear();
		for (i, r) in self.rows.iter().enumerate() {
			self.row_of.insert(r.pid, i);
		}
	}

	/// Accepts the ordered rows `ui.luau` arranged (`ui.cap.call("procs",
	/// "sync", { rows })`, comma-separated [`ViewRow::parse`] rows), restamping
	/// only rows whose state or sample metrics changed.
	fn sync_rows(&mut self, args: &Json) -> Result<(), String> {
		let rows = args
			.get("rows")
			.and_then(Json::as_str)
			.ok_or("sync expects rows")?;
		let seq = self.snap.as_ref().map(|s| s.seq);
		let new_seq = seq.is_some() && self.stamped_seq != seq;
		if new_seq {
			self.stamped_seq = seq;
		}
		let old_by_pid: HashMap<u32, (usize, u64)> = self
			.rows
			.iter()
			.enumerate()
			.map(|(i, r)| (r.pid, (i, r.stamp)))
			.collect();
		let mut next = Vec::with_capacity(self.rows.len());
		let mut any_changed = false;
		for item in rows.split(',').filter(|item| !item.is_empty()) {
			let mut row = ViewRow::parse(item).ok_or_else(|| format!("bad sync row {item:?}"))?;
			let pid = row.pid;
			if !self.by_pid.contains_key(&pid) {
				continue;
			}
			if !new_seq
				&& let Some(&(old_idx, old_stamp)) = old_by_pid.get(&pid)
				&& self.rows[old_idx].signature() == row.signature()
			{
				row.stamp = old_stamp;
				if old_idx != next.len() {
					any_changed = true;
				}
			} else {
				self.next_stamp = self.next_stamp.wrapping_add(1);
				row.stamp = self.next_stamp;
				any_changed = true;
			}
			next.push(row);
		}
		if any_changed || next.len() != self.rows.len() {
			self.rows = next;
			self.rebuild_row_index();
			self.view_revision = self.view_revision.wrapping_add(1);
		}
		Ok(())
	}

	/// Builds the raw snapshot payload for `ui.cap.request("procs",
	/// "snapshot")`.
	pub fn snapshot_json(&self) -> Json {
		let mut root = Map::new();
		root.insert("sampled".into(), json!(self.snap.is_some()));
		root.insert("seq".into(), json!(self.snap.as_ref().map_or(0, |s| s.seq)));
		root.insert("now".into(), json!(stencil_time::clock::now().as_second()));
		if let Some(own) = self.own {
			root.insert("own".into(), json!(own));
		}
		if let Some(note) = &self.note {
			root.insert("note".into(), json!(note));
		}
		let history: Vec<Vec<f32>> = self
			.history
			.iter()
			.map(|h| {
				h.iter()
					.map(|s| (s.clamp(0.0, 1.0) * 1000.0).round() / 1000.0)
					.collect()
			})
			.collect();
		root.insert("history".into(), json!(history));
		root.insert("settings".into(), json!(self.settings));
		if let Some(snap) = &self.snap {
			let t = &snap.totals;
			let mut totals = Map::new();
			totals.insert("cpu".into(), json!(t.cpu));
			totals.insert("cores".into(), json!(t.cores.len()));
			totals.insert("memoryUsed".into(), json!(t.memory_used));
			totals.insert("memoryTotal".into(), json!(t.memory_total));
			totals.insert("swapUsed".into(), json!(t.swap_used));
			totals.insert("swapTotal".into(), json!(t.swap_total));
			totals.insert("uptime".into(), json!(t.uptime));
			if let Some(gpu) = t.gpu {
				totals.insert("gpu".into(), json!(gpu));
			}
			if let Some(load) = t.load {
				totals.insert("load".into(), json!(load));
			}
			root.insert("totals".into(), Json::Object(totals));
			let procs: Vec<Json> = snap
				.procs
				.iter()
				.map(|p| proc_json(p, &self.app_icons))
				.collect();
			root.insert("procs".into(), Json::Array(procs));
		} else {
			root.insert("procs".into(), Json::Array(Vec::new()));
		}
		Json::Object(root)
	}

	/// Raw row payload for `ui.vlist` (`ui.luau` formats columns and bars).
	fn row_json(&self, index: usize) -> Json {
		let Some(vr) = self.rows.get(index) else {
			return Json::Null;
		};
		let Some(snap) = &self.snap else {
			return Json::Null;
		};
		let Some(&idx) = self.by_pid.get(&vr.pid) else {
			return Json::Null;
		};
		let p = &snap.procs[idx];
		let mut map = Map::new();
		map.insert("pid".into(), json!(p.pid));
		let program = Program::of_process(&p.name, &p.cmd);
		map.insert("icon".into(), json!(program.icon().name()));
		// A catalogued program keeps its tile: `node …/bin/claude` is Claude, not
		// node.exe.
		if program == Program::Other
			&& let Some(exe) = &p.exe
			&& let Some(token) = self.app_icons.get(exe)
		{
			map.insert("appIcon".into(), json!(token));
		}
		map.insert("name".into(), json!(p.name));
		map.insert("cmd".into(), json!(p.cmd));
		if let Some(user) = &p.user {
			map.insert("user".into(), json!(user));
		}
		map.insert("state".into(), json!(state_code(p.state)));
		map.insert("cpu".into(), json!(p.cpu));
		map.insert("memory".into(), json!(p.memory));
		map.insert("maxMemory".into(), json!(self.max_memory));
		if let Some(gpu) = p.gpu {
			map.insert("gpu".into(), json!(gpu));
		}
		if let Some(threads) = p.threads {
			map.insert("threads".into(), json!(threads));
		}
		map.insert("disk".into(), json!(p.disk_read + p.disk_write));
		map.insert("depth".into(), json!(vr.depth));
		map.insert("kids".into(), json!(vr.kids));
		map.insert("helpers".into(), json!(vr.helpers));
		map.insert("shut".into(), json!(vr.shut));
		map.insert("context".into(), json!(vr.context));
		map.insert("on".into(), json!(vr.on));
		map.insert("cur".into(), json!(vr.cur));
		map.insert("own".into(), json!(Some(p.pid) == self.own));
		Json::Object(map)
	}

	/// Handles a renderer capability call (`sync` or `settings`).
	pub fn call(&mut self, op: &str, args: &Json) -> Result<Json, String> {
		match op {
			"sync" => {
				self.sync_rows(args)?;
				Ok(json!(true))
			},
			"settings" => {
				self.apply(Settings::from_json(args));
				Ok(json!(true))
			},
			_ => Err(format!("unknown call: {op}")),
		}
	}
}

/// Raw process record serialized inside `snapshot` (absent optionals omitted).
fn proc_json(p: &Proc, app_icons: &HashMap<PathBuf, String>) -> Json {
	let mut map = Map::new();
	map.insert("pid".into(), json!(p.pid));
	if let Some(parent) = p.parent {
		map.insert("parent".into(), json!(parent));
	}
	map.insert("born".into(), json!(p.born));
	map.insert("name".into(), json!(p.name));
	if let Some(user) = &p.user {
		map.insert("user".into(), json!(user));
	}
	map.insert("state".into(), json!(state_code(p.state)));
	map.insert("cpu".into(), json!(p.cpu));
	map.insert("memory".into(), json!(p.memory));
	if let Some(gpu) = p.gpu {
		map.insert("gpu".into(), json!(gpu));
	}
	if let Some(gm) = p.gpu_memory {
		map.insert("gpuMemory".into(), json!(gm));
	}
	if let Some(threads) = p.threads {
		map.insert("threads".into(), json!(threads));
	}
	map.insert("diskRead".into(), json!(p.disk_read));
	map.insert("diskWrite".into(), json!(p.disk_write));
	map.insert("started".into(), json!(p.started));
	map.insert("cmd".into(), json!(p.cmd));
	let program = Program::of_process(&p.name, &p.cmd);
	if let Some(exe) = &p.exe {
		map.insert("exe".into(), json!(exe.display().to_string()));
		if program == Program::Other
			&& let Some(token) = app_icons.get(exe)
		{
			map.insert("appIcon".into(), json!(token));
		}
	}
	map.insert("icon".into(), json!(program.icon().name()));
	Json::Object(map)
}

/// The capability granted to one instance (`ui.luau`).
pub struct ProcsCap {
	shared: Rc<RefCell<Shared>>,
	signal: Signal,
}

impl ProcsCap {
	pub const fn new(shared: Rc<RefCell<Shared>>, signal: Signal) -> Self {
		Self { shared, signal }
	}
}

impl Capability for ProcsCap {
	fn open(&self, _: &Access, _params: &Json) -> Result<Rc<dyn Rows>, String> {
		Ok(Rc::new(Table::Pane(Rc::downgrade(&self.shared))))
	}

	fn request(&self, _: &Access, op: &str, _args: &Json) -> Result<Json, String> {
		match op {
			"snapshot" => Ok(self.shared.borrow().snapshot_json()),
			_ => Err(format!("unknown request: {op}")),
		}
	}

	fn call(&self, _: &Access, op: &str, args: &Json, reply: Reply) {
		let result = {
			let mut shared = self.shared.borrow_mut();
			let r = shared.call(op, args);
			if r.is_ok() && op == "settings" {
				shared.wake.wake();
			}
			r
		};
		reply.settle(result);
	}

	fn revision(&self) -> u64 {
		self.shared.borrow().revision
	}

	fn signal(&self) -> &Signal {
		&self.signal
	}
}

/// A model's rows as `ui.vlist` pages them: only the window in view is turned
/// into JSON records.
enum Table {
	Pane(Weak<RefCell<Shared>>),
	Standalone(Rc<RefCell<Shared>>),
}

impl Table {
	fn read<T>(&self, f: impl FnOnce(&Shared) -> T) -> Option<T> {
		match self {
			Self::Pane(model) => Some(f(&model.upgrade()?.borrow())),
			Self::Standalone(model) => Some(f(&model.borrow())),
		}
	}
}

impl Rows for Table {
	fn revision(&self) -> u64 {
		self.read(|s| s.view_revision).unwrap_or(u64::MAX)
	}

	fn len(&self) -> usize {
		self.read(|s| s.rows.len()).unwrap_or_default()
	}

	fn key(&self, index: usize) -> (u64, u64) {
		self
			.read(|s| {
				s.rows
					.get(index)
					.map_or_default(|r| (u64::from(r.pid), r.stamp))
			})
			.unwrap_or_default()
	}

	fn row(&self, index: usize) -> Json {
		self.read(|s| s.row_json(index)).unwrap_or(Json::Null)
	}

	fn index_of(&self, key: u64) -> Option<usize> {
		let pid = u32::try_from(key).ok()?;
		self.read(|s| s.row_of.get(&pid).copied())?
	}
}

/// Every task-manager block's model in a window, by pane.
pub type Models = Rc<RefCell<HashMap<u64, Rc<RefCell<Shared>>>>>;

/// A standalone view opened by a plugin apart from any block.
pub struct Standalone {
	pub host:  crate::session::hosts::HostId,
	pub model: Weak<RefCell<Shared>>,
}

/// The standalone views opened in a window.
pub type Standalones = Rc<RefCell<Vec<Standalone>>>;

/// The window's `procs` capability (`Tern::capabilities`), for plugins.
pub struct Registry {
	models:      Models,
	standalones: Standalones,
	signal:      Signal,
	wake:        stencil_thread::Wake,
}

impl Registry {
	pub const fn new(
		models: Models,
		standalones: Standalones,
		signal: Signal,
		wake: stencil_thread::Wake,
	) -> Self {
		Self { models, standalones, signal, wake }
	}

	fn block(&self, cx: &Access, args: &Json) -> Result<Rc<RefCell<Shared>>, String> {
		let pane = args
			.get("pane")
			.and_then(Json::as_u64)
			.ok_or("name a pane")?;
		cx.same_host(u64::from(crate::session::hosts::host_of(pane)))?;
		self
			.models
			.borrow()
			.get(&pane)
			.cloned()
			.ok_or_else(|| String::from("no task-manager block"))
	}
}

impl Capability for Registry {
	fn open(&self, cx: &Access, params: &Json) -> Result<Rc<dyn Rows>, String> {
		if params.get("pane").is_some() {
			let model = Rc::downgrade(&self.block(cx, params)?);
			return Ok(Rc::new(Table::Pane(model)));
		}
		use crate::session::hosts;
		let host = match params.get("host") {
			None | Some(Json::Null) => hosts::LOCAL,
			Some(host) => host
				.as_u64()
				.and_then(|h| hosts::HostId::try_from(h).ok())
				.ok_or("no such host")?,
		};
		cx.same_host(u64::from(host))?;
		let host = if hosts::on_this_machine(host) {
			hosts::LOCAL
		} else {
			host
		};
		let text = |k: &str| params.get(k).and_then(Json::as_str);
		let block = ProcsBlock {
			sort:       text("sort")
				.map(|c| {
					Column::ALL
						.into_iter()
						.find(|k| k.code() == c)
						.ok_or_else(|| format!("no column {c}"))
				})
				.transpose()?
				.unwrap_or(Column::Cpu),
			descending: params
				.get("descending")
				.and_then(Json::as_bool)
				.unwrap_or(true),
			tree:       params
				.get("tree")
				.and_then(Json::as_bool)
				.unwrap_or_default(),
		};
		let settings = Settings { block, run: true, ..Settings::default() };
		let own = (host == hosts::LOCAL).then(std::process::id);
		let mut shared = Shared::new(settings, own);
		shared.standalone_filter = Some(text("filter").unwrap_or_default().to_lowercase());
		let model = Rc::new(RefCell::new(shared));
		self
			.standalones
			.borrow_mut()
			.push(Standalone { host, model: Rc::downgrade(&model) });
		self.wake.wake();
		Ok(Rc::new(Table::Standalone(model)))
	}

	fn request(&self, cx: &Access, op: &str, args: &Json) -> Result<Json, String> {
		match op {
			"snapshot" => Ok(self.block(cx, args)?.borrow().snapshot_json()),
			_ => Err(format!("unknown request: {op}")),
		}
	}

	fn revision(&self) -> u64 {
		let models = self.models.borrow();
		let standalones = self.standalones.borrow();
		let live: Vec<_> = standalones
			.iter()
			.filter_map(|s| s.model.upgrade())
			.collect();
		models
			.values()
			.chain(&live)
			.map(|s| {
				let s = s.borrow();
				s.revision.wrapping_add(s.view_revision)
			})
			.fold((models.len() + live.len()) as u64, u64::wrapping_add)
	}

	fn signal(&self) -> &Signal {
		&self.signal
	}
}

/// The `procs` grant of a browser's view of a task-manager block, built on the
/// daemon that owns the processes (`daemon/server/bundled.rs`): standard
/// `Capability` + `pump`, with no private host backchannel.
#[cfg(desktop)]
pub fn daemon_grants(poke: crate::view::bundled::Poke) -> crate::view::bundled::DaemonGrant {
	let hosted = Rc::new(RefCell::new(Hosted::new(stencil_thread::Wake::new(move || poke()))));
	let caps = hosted.borrow().grant();
	let pump: Rc<dyn Fn()> = Rc::new({
		let hosted = hosted.clone();
		move || hosted.borrow_mut().land()
	});
	crate::view::bundled::DaemonGrant { caps, pump }
}

/// A daemon's `procs` capability for one browser view: a lease on the daemon's
/// sampler and its [`Shared`] model, woken through the normal [`Signal`].
#[cfg(desktop)]
pub struct Hosted {
	shared: Rc<RefCell<Shared>>,
	signal: Signal,
	lease:  stencil_procs::Lease,
	told:   Option<(bool, usize)>,
}

#[cfg(desktop)]
impl Hosted {
	fn new(wake: stencil_thread::Wake) -> Self {
		let mut shared = Shared::new(Settings::default(), None);
		shared.wake = wake.clone();
		if !stencil_procs::SUPPORTED {
			shared.note = Some(
				tr!("widgets.procs.process_sampling_is_unavailable_on_this_platform").into_owned(),
			);
		}
		Self {
			shared: Rc::new(RefCell::new(shared)),
			signal: Signal::default(),
			lease:  stencil_procs::Hub::shared().lease(wake),
			told:   None,
		}
	}

	fn grant(&self) -> tern_plugins::replica::cap::Caps {
		let caps = tern_plugins::replica::cap::Caps::default();
		caps.grant("procs", Rc::new(ProcsCap::new(self.shared.clone(), self.signal.clone())));
		caps
	}

	fn steer(&mut self) {
		let settings = self.shared.borrow().settings.clone();
		let on = settings.run && !settings.paused;
		if self.told == Some((on, settings.interval)) {
			return;
		}
		self.told = Some((on, settings.interval));
		let every = std::time::Duration::from_millis(INTERVALS[settings.interval]);
		if let Err(error) = self.lease.run(on, every) {
			tracing::warn!(%error, "cannot start the process sampler");
			self.shared.borrow_mut().note = Some(error.to_string());
		}
	}

	fn land(&mut self) {
		self.steer();
		let changed = {
			let mut s = self.shared.borrow_mut();
			if let Some(latest) = self.lease.latest() {
				s.sample(Some(&latest));
			}
			s.refresh()
		};
		if changed {
			self.signal.publish(None);
		}
	}
}

#[cfg(test)]
mod tests {
	use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

	use serde_json::json;
	use stencil_procs::{Proc, Snapshot, State, Totals};
	use tern_plugins::replica::cap::{Access, Capability, Signal};

	use super::{ProcsCap, Settings, Shared};
	use crate::session::procs::{Column, ProcsBlock};

	fn proc(pid: u32, parent: Option<u32>, name: &str, cpu: f32) -> Proc {
		Proc {
			pid,
			parent,
			name: name.to_owned(),
			exe: None,
			cwd: None,
			cmd: vec![name.to_owned()],
			user: Some(String::from("can")),
			state: State::Sleeping,
			cpu,
			memory: 1024,
			gpu: None,
			gpu_memory: None,
			disk_read: 0,
			disk_write: 0,
			threads: Some(2),
			started: 0,
			born: 0,
		}
	}

	fn snapshot(seq: u64, procs: Vec<Proc>) -> Arc<Snapshot> {
		Arc::new(Snapshot { seq, procs, totals: Totals::default(), took: Duration::ZERO })
	}

	fn shared(tree: bool, own: Option<u32>) -> Rc<RefCell<Shared>> {
		let block = ProcsBlock { sort: Column::Pid, descending: false, tree };
		Rc::new(RefCell::new(Shared::new(Settings { block, ..Settings::default() }, own)))
	}

	#[test]
	fn the_view_pages_records_and_restamps_only_rows_whose_selection_flips() {
		let shared = shared(false, Some(2));
		let snap = snapshot(1, (1..=3).map(|pid| proc(pid, None, "p", 0.0)).collect());
		shared.borrow_mut().sample(Some(&snap));
		shared
			.borrow_mut()
			.call("sync", &json!({ "rows": "1:0:0:0,2:0:0:0,3:0:0:0" }))
			.unwrap();
		let cap = ProcsCap::new(shared.clone(), Signal::default());
		let rows = cap
			.open(&Access::new("", "", 0, None, Vec::new()), &serde_json::Value::Null)
			.expect("a view");
		assert_eq!(rows.len(), 3);
		let record = rows.row(1);
		assert_eq!(record["pid"], 2);
		assert_eq!(record["own"], true, "Tern's own process is marked");
		let before: Vec<_> = (0..3).map(|i| rows.key(i)).collect();
		// Row 3 turns on (8) and current (16).
		shared
			.borrow_mut()
			.call("sync", &json!({ "rows": "1:0:0:0,2:0:0:0,3:0:0:24" }))
			.unwrap();
		let after: Vec<_> = (0..3).map(|i| rows.key(i)).collect();
		assert_eq!(before[0], after[0], "an untouched row keeps its stamp");
		assert_eq!(before[1], after[1]);
		assert_ne!(before[2], after[2], "the newly selected row restamps");
		assert_eq!(rows.index_of(3), Some(2));
		assert_eq!(rows.row(9), serde_json::Value::Null);
	}

	#[test]
	fn a_standalone_view_lives_as_long_as_its_handle_and_reads_no_block() {
		let registry = super::Registry::new(
			super::Models::default(),
			super::Standalones::default(),
			Signal::default(),
			stencil_thread::Wake::Noop,
		);
		let host = Access::new("", "", 0, None, Vec::new());
		assert!(registry.open(&host, &json!({"pane": 9})).is_err(), "no such block");
		assert!(registry.open(&host, &json!({"sort": "size"})).is_err(), "only the columns");
		let remote = Access::new("p", "main", 1, None, vec!["procs".into()]);
		assert!(
			registry.open(&remote, &json!({"host": 0})).is_err(),
			"a lease on another connection never reaches this machine's processes"
		);
		let rows = registry
			.open(&host, &json!({"sort": "memory", "descending": false, "filter": "node"}))
			.expect("this machine's processes");
		let held = registry.standalones.borrow()[0]
			.model
			.upgrade()
			.expect("held by its handle");
		{
			let s = held.borrow();
			assert_eq!(s.settings.block.sort, Column::Memory);
			assert!(!s.settings.block.descending);
			assert_eq!(registry.standalones.borrow()[0].host, crate::session::hosts::LOCAL);
		}
		held
			.borrow_mut()
			.sample(Some(&snapshot(1, vec![proc(1, None, "node", 0.0), proc(2, None, "zsh", 0.0)])));
		assert_eq!(rows.len(), 1);
		drop(held);
		drop(rows);
		assert_eq!(
			registry.standalones.borrow()[0].model.strong_count(),
			0,
			"dropping the handle releases the view (and the sampler's lease)"
		);
	}

	#[test]
	fn settings_cross_a_renderer_whole_even_as_luau_floats() {
		let sent = Settings {
			block:         ProcsBlock {
				sort:       Column::Memory,
				descending: true,
				tree:       true,
			},
			paused:        true,
			interval:      3,
			run:           true,
			phone:         true,
			profile:       true,
			stoppable:     true,
			page_rows:     31,
			pops:          2,
			filter:        (5, String::from("node")),
			window_copies: false,
		};
		assert_eq!(Settings::from_json(&serde_json::to_value(&sent).unwrap()), sent);
		let floats = json!({"interval": 1.0, "pops": 4.0, "page_rows": 9.0, "filter": [2.0, "x"]});
		let got = Settings::from_json(&floats);
		assert_eq!((got.interval, got.pops, got.page_rows), (1, 4, 9));
		assert_eq!(got.filter, (2, String::from("x")));
		assert_eq!(
			Settings::from_json(&json!({"interval": 99})).interval,
			3,
			"clamped to the offered"
		);
	}

	#[cfg(native)]
	#[test]
	fn the_renderer_draws_the_providers_rows_and_traces_from_its_samples() {
		use tern_plugins::replica::{Script, UiOp, cap::Caps};

		let shared = shared(false, None);
		let at = |seq, cpu| {
			Arc::new(Snapshot {
				seq,
				procs: vec![proc(1, None, "init", 0.0), proc(2, None, "zsh", 0.0)],
				totals: Totals { cpu, ..Totals::default() },
				took: Duration::ZERO,
			})
		};
		shared.borrow_mut().sample(Some(&at(1, 50.0)));
		shared.borrow_mut().sample(Some(&at(2, 100.0)));
		shared.borrow_mut().refresh();

		let caps = Caps::default();
		caps.grant("procs", Rc::new(ProcsCap::new(shared.clone(), Signal::default())));
		let access = Access::new("procs.ui", "ui.luau", 0, Some(1), vec!["procs".into()]);
		let script = Script::with_caps(super::super::UI.script(), caps.lease(access)).unwrap();
		let ops = script.model(true, &super::super::labels()).unwrap();
		let sent = script.take_sent();
		let mirror = sent
			.iter()
			.find(|ev| ev.key == "procs" && ev.name == "sync")
			.expect("initial mirror");
		let mirror: serde_json::Value = serde_json::from_str(&mirror.value).unwrap();
		assert_eq!(mirror["total"], 2);
		let text = |key: &str| {
			ops.iter().rev().find_map(|op| match op {
				UiOp::Text(k, v) if k == key => Some(v.clone()),
				_ => None,
			})
		};
		assert_eq!(text("list#1/lbl/n").as_deref(), Some("init"));
		assert_eq!(text("list#2/lbl/n").as_deref(), Some("zsh"));
		let svg = ops
			.iter()
			.find_map(|op| match op {
				UiOp::Svg(k, v) if k == "root/bar/meters/cpu/trace" => Some(v.as_str()),
				_ => None,
			})
			.expect("the CPU trace");
		assert!(svg.contains(r#"viewBox="0 0 240 26" preserveAspectRatio="none""#), "{svg}");
		assert!(
			svg.contains(
				r#"d="M235.9 26.0L235.9 13.0L240.0 1.0L240.0 26.0Z" fill="currentColor" fill-opacity="0.14""#
			),
			"{svg}"
		);
		assert!(svg.contains(r#"d="M235.9 13.0L240.0 1.0" fill="none""#), "{svg}");
		assert!(svg.contains(r#"vector-effect="non-scaling-stroke""#), "{svg}");
	}

	#[cfg(native)]
	#[test]
	fn footer_keycaps_follow_host_provided_keys() {
		use tern_plugins::replica::{Script, UiOp, cap::Caps};

		let shared = shared(false, None);
		let snap = Arc::new(Snapshot {
			seq:    1,
			procs:  vec![proc(1, None, "init", 0.0)],
			totals: Totals::default(),
			took:   Duration::ZERO,
		});
		shared.borrow_mut().sample(Some(&snap));
		shared.borrow_mut().refresh();

		let caps = Caps::default();
		caps.grant("procs", Rc::new(ProcsCap::new(shared, Signal::default())));
		let access = Access::new("procs.ui", "ui.luau", 0, Some(1), vec!["procs".into()]);
		let script = Script::with_caps(super::super::UI.script(), caps.lease(access)).unwrap();
		let labels = super::super::labels();
		let ops = script.model(true, &labels).unwrap();

		let texts_under = |ops: &[UiOp], prefix: &str| -> Vec<String> {
			ops.iter()
				.filter_map(|op| match op {
					UiOp::Text(k, v) if k.starts_with(prefix) => Some(v.clone()),
					_ => None,
				})
				.collect()
		};
		let quit_caps = texts_under(&ops, "root/foot/quit/k");
		let force_caps = texts_under(&ops, "root/foot/force/k");
		if cfg!(any(target_os = "windows", target_os = "linux", target_os = "android")) {
			assert!(quit_caps.contains(&String::from("Backspace")), "{quit_caps:?}");
			assert!(!quit_caps.contains(&String::from("⌫")), "{quit_caps:?}");
			assert!(force_caps.contains(&String::from("Ctrl")), "{force_caps:?}");
			assert!(force_caps.contains(&String::from("Backspace")), "{force_caps:?}");
			assert!(!force_caps.contains(&String::from("⌘")), "{force_caps:?}");
		} else {
			assert!(quit_caps.contains(&String::from("⌫")), "{quit_caps:?}");
			assert!(force_caps.contains(&String::from("⌘")), "{force_caps:?}");
		}

		let updated = script
			.model(false, &json!({ "keys": { "quit": ["Del"], "forceQuit": ["Alt", "Del"] } }))
			.unwrap();
		let quit_updated = texts_under(&updated, "root/foot/quit/k");
		let force_updated = texts_under(&updated, "root/foot/force/k");
		assert!(quit_updated.contains(&String::from("Del")), "{quit_updated:?}");
		assert!(force_updated.contains(&String::from("Alt")), "{force_updated:?}");
		assert!(force_updated.contains(&String::from("Del")), "{force_updated:?}");
	}

	/// `%` is special in the replacement of Luau's `string.gsub`: a label, name
	/// or filter holding one must land in its template as written.
	#[cfg(native)]
	#[test]
	fn percent_signs_in_labels_names_and_filters_draw_as_written() {
		use tern_plugins::replica::{Script, UiEvent, UiOp, cap::Caps};

		let shared = shared(false, None);
		{
			let mut s = shared.borrow_mut();
			s.settings.block.sort = Column::Cpu;
			s.settings.block.descending = true;
			s.settings.phone = true;
			s.sample(Some(&snapshot(1, vec![
				proc(1, None, "100%", 0.0),
				proc(2, Some(1), "zsh", 0.0),
			])));
			s.refresh();
		}
		let caps = Caps::default();
		caps.grant("procs", Rc::new(ProcsCap::new(shared, Signal::default())));
		let access = Access::new("procs.ui", "ui.luau", 0, Some(1), vec!["procs".into()]);
		let script = Script::with_caps(super::super::UI.script(), caps.lease(access)).unwrap();
		let ja = stencil_i18n::Locale::parse("ja").unwrap();
		let labels = stencil_i18n::with_locale(ja, super::super::labels);
		let cpu = labels["columns"]
			.as_array()
			.and_then(|columns| columns.iter().find(|c| c["code"] == "cpu"))
			.and_then(|c| c["label"].as_str())
			.expect("the CPU column");
		assert!(cpu.contains('%') && !cpu.starts_with("% "), "{cpu}");

		let filled = |template: &str, slots: &[(&str, &str)]| {
			let template = labels["labels"][template].as_str().expect("a template");
			slots
				.iter()
				.fold(template.to_owned(), |text, (slot, value)| {
					assert!(text.contains(slot), "{text} holds {slot}");
					text.replace(slot, value)
				})
		};
		let attr = |ops: &[UiOp], key: &str, name: &str| {
			ops.iter().rev().find_map(|op| match op {
				UiOp::Attr(k, n, v) if k == key && n == name => Some(v.clone()),
				_ => None,
			})
		};
		let host = |msg: serde_json::Value| {
			script
				.event(&UiEvent {
					key: String::from("procs"),
					name: String::from("click"),
					value: msg.to_string(),
					..UiEvent::default()
				})
				.unwrap()
		};
		let ops = script.model(true, &labels).unwrap();
		let order = labels["labels"]["biggestFirst"].as_str().expect("an order");
		assert_eq!(
			attr(&ops, "root/chips/row/sort", "aria-label"),
			Some(filled("sortByTitle", &[("__BY__", cpu), ("__ORD__", order)]))
		);
		assert_eq!(
			attr(&ops, "root/bar/meters/cpu", "aria-label"),
			Some(filled("sortByCard", &[("__VAL__", cpu)]))
		);

		let ops = host(json!({ "cmd": "page", "pid": 2 }));
		let facts = attr(&ops, "root/page2", "title").expect("the process's facts");
		let parent = filled("factParent", &[("__P__", "1"), ("__N__", " (100%)")]);
		assert!(facts.split(" · ").any(|fact| fact == parent), "{facts}");
		host(json!({ "cmd": "pop_page" }));

		// Luau refuses the first in a replacement and reads `%1` as the match.
		for query in ["50%", "50%1"] {
			let ops = host(json!({ "cmd": "filter", "text": query }));
			assert_eq!(
				attr(&ops, "root/chips/row/filter", "aria-label"),
				Some(filled("filterOf", &[("__VAL__", query)]))
			);
		}
	}

	#[cfg(all(native, windows))]
	#[test]
	fn production_handoff_grants_renders_and_remounts_real_windows_exe() {
		use std::{collections::HashMap, path::PathBuf};

		use tern_plugins::replica::{Instance, NativeLeases, UiEvent, cap::Caps};

		let notepad = std::env::var_os("SystemRoot")
			.map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from)
			.join(r"System32\notepad.exe");
		assert!(notepad.exists(), "expected {}", notepad.display());
		let mut p1 = proc(1, None, "notepad.exe", 5.0);
		p1.exe = Some(notepad);
		let p2 = proc(2, None, "zsh", 1.0);
		let snap = snapshot(1, vec![p1, p2]);

		let select = |pid: u32| UiEvent {
			key: String::from("procs"),
			name: String::from("click"),
			value: json!({ "cmd": "select", "pid": pid }).to_string(),
			target: String::from("procs"),
			..Default::default()
		};
		let mount = |doc: &mut stencil_ui::Document,
		             owner: stencil_ui::NodeId,
		             shared_dom: &Rc<RefCell<Shared>>,
		             signal: &Signal| {
			let caps = Caps::default();
			caps.grant("procs", Rc::new(ProcsCap::new(shared_dom.clone(), signal.clone())));
			let feel = Rc::default();
			let host = crate::view::replica::host(
				NativeLeases::default(),
				caps.lease(Access::new("procs.ui", "ui.luau", 0, Some(1), vec!["procs".into()])),
				&feel,
			);
			Instance::mount_with(super::super::UI.script(), doc, owner, super::super::labels(), host)
				.unwrap()
		};

		let mut doc = stencil_ui::Document::new();
		let body = doc.body();
		let owner = doc.create(stencil_ui::Tag::Div);
		doc.append(body, owner);

		let shared_dom = shared(false, None);
		shared_dom.borrow_mut().sample(Some(&snap));
		shared_dom.borrow_mut().refresh();
		let dom_signal = Signal::default();
		let instance = mount(&mut doc, owner, &shared_dom, &dom_signal);
		assert!(instance.enabled());

		instance.event(&mut doc, &select(1)).unwrap();
		assert!(doc.query_all_in(owner, ".pr-fic.app").unwrap().is_empty());

		let mut icons = super::super::icons::AppIcons::default();
		let mut granted = HashMap::new();
		let pump = |doc: &mut stencil_ui::Document,
		            icons: &mut super::super::icons::AppIcons,
		            snap: &Snapshot,
		            granted: &mut HashMap<PathBuf, String>,
		            shared_dom: &Rc<RefCell<Shared>>,
		            instance: &Instance,
		            signal: &Signal| {
			super::super::sync_view_app_icons(
				doc,
				icons,
				Some(snap),
				granted,
				shared_dom,
				&mut |ui, tok, key| instance.grant_image(ui, tok, key),
				&mut |ui, tok| instance.revoke_image(ui, tok),
			);
			signal.publish(Some(doc));
		};

		pump(&mut doc, &mut icons, &snap, &mut granted, &shared_dom, &instance, &dom_signal);
		let deadline = std::time::Instant::now() + Duration::from_secs(5);
		while icons.has_pending() && std::time::Instant::now() < deadline {
			std::thread::sleep(Duration::from_millis(5));
			pump(&mut doc, &mut icons, &snap, &mut granted, &shared_dom, &instance, &dom_signal);
		}
		assert!(!icons.has_pending());
		assert_eq!(granted.len(), 1);
		assert_eq!(doc.query_all_in(owner, ".pr-fic.app").unwrap().len(), 1);

		// Fallback row keeps catalog glyph instead of stale app icon.
		instance.event(&mut doc, &select(2)).unwrap();
		assert!(doc.query_all_in(owner, ".pr-fic.app").unwrap().is_empty());
		assert_eq!(doc.query_all_in(owner, ".pr-fic").unwrap().len(), 1);

		// Remount resets `Shared` and `granted` while reusing `AppIcons` cache.
		instance.unmount(&mut doc).unwrap();
		shared_dom.borrow_mut().clear_app_icons();
		let owner2 = doc.create(stencil_ui::Tag::Div);
		doc.append(body, owner2);
		let remount_signal = Signal::default();
		let instance2 = mount(&mut doc, owner2, &shared_dom, &remount_signal);
		let mut granted2 = HashMap::new();
		instance2.event(&mut doc, &select(1)).unwrap();
		assert!(doc.query_all_in(owner2, ".pr-fic.app").unwrap().is_empty());
		pump(&mut doc, &mut icons, &snap, &mut granted2, &shared_dom, &instance2, &remount_signal);
		assert!(instance2.enabled());
		assert_eq!(granted2.len(), 1);
		assert_eq!(doc.query_all_in(owner2, ".pr-fic.app").unwrap().len(), 1);
		instance2.unmount(&mut doc).unwrap();
	}

	#[cfg(all(native, windows))]
	#[test]
	fn capacity_churn_evicts_revokes_and_drops_stale_pending_results() {
		use std::{
			collections::HashMap,
			path::{Path, PathBuf},
		};

		use tern_plugins::replica::{Instance, NativeLeases, UiEvent, cap::Caps};

		let slow_path = PathBuf::from(r"A:\bin\zz_slow_079.exe");
		let slow_for_ext = slow_path.clone();
		let (started_tx, started_rx) = flume::bounded(1);
		let (release_tx, release_rx) = flume::bounded(1);
		let make_icon =
			|| stencil_procs::AppIcon { width: 2, height: 2, rgba_premul: vec![255; 16] };
		let mut icons = super::super::icons::AppIcons::with_extractor(Arc::new(move |path| {
			if path == slow_for_ext.as_path() {
				let _ = started_tx.send(());
				let _ = release_rx.recv_timeout(Duration::from_secs(5));
			}
			Some(make_icon())
		}));

		let make_snap = |seq: u64, range: std::ops::Range<u32>, extra: Option<&Path>| {
			let mut procs = Vec::new();
			for i in range {
				let mut p = proc(i + 1, None, &format!("app_{i:03}.exe"), 1.0);
				p.exe = Some(PathBuf::from(format!(r"A:\bin\app_{i:03}.exe")));
				procs.push(p);
			}
			if let Some(exe) = extra {
				let mut p = proc(999, None, "zz_slow_079.exe", 2.0);
				p.exe = Some(exe.to_path_buf());
				procs.push(p);
			}
			snapshot(seq, procs)
		};

		let mut doc = stencil_ui::Document::new();
		let body = doc.body();
		let owner = doc.create(stencil_ui::Tag::Div);
		doc.append(body, owner);
		let shared_dom = shared(false, None);
		let dom_signal = Signal::default();
		let caps = Caps::default();
		caps.grant("procs", Rc::new(ProcsCap::new(shared_dom.clone(), dom_signal.clone())));
		let feel = Rc::default();
		let host = crate::view::replica::host(
			NativeLeases::default(),
			caps.lease(Access::new("procs.ui", "ui.luau", 0, Some(2), vec!["procs".into()])),
			&feel,
		);
		let instance = Instance::mount_with(
			super::super::UI.script(),
			&mut doc,
			owner,
			super::super::labels(),
			host,
		)
		.unwrap();

		let select = |pid: u32| UiEvent {
			key: String::from("procs"),
			name: String::from("click"),
			value: json!({ "cmd": "select", "pid": pid }).to_string(),
			target: String::from("procs"),
			..Default::default()
		};
		let mut granted = HashMap::new();
		let sync_once = |doc: &mut stencil_ui::Document,
		                 icons: &mut super::super::icons::AppIcons,
		                 snap: &Snapshot,
		                 granted: &mut HashMap<PathBuf, String>| {
			{
				let mut s = shared_dom.borrow_mut();
				s.sample(Some(&Arc::new(snap.clone())));
				s.refresh();
			}
			super::super::sync_view_app_icons(
				doc,
				icons,
				Some(snap),
				granted,
				&shared_dom,
				&mut |ui, tok, key| instance.grant_image(ui, tok, key),
				&mut |ui, tok| instance.revoke_image(ui, tok),
			);
			dom_signal.publish(Some(doc));
		};
		let sync_settled = |doc: &mut stencil_ui::Document,
		                    icons: &mut super::super::icons::AppIcons,
		                    snap: &Snapshot,
		                    granted: &mut HashMap<PathBuf, String>| {
			sync_once(doc, icons, snap, granted);
			let deadline = std::time::Instant::now() + Duration::from_secs(5);
			while icons.has_pending() && std::time::Instant::now() < deadline {
				std::thread::sleep(Duration::from_millis(2));
				sync_once(doc, icons, snap, granted);
			}
			assert!(!icons.has_pending());
		};

		// Fill cache cleanly to MAX_CACHED_ICONS (64).
		let snap1 = make_snap(1, 0..64, None);
		sync_settled(&mut doc, &mut icons, &snap1, &mut granted);
		assert_eq!(icons.len(), super::super::icons::MAX_CACHED_ICONS);
		assert_eq!(granted.len(), super::super::icons::MAX_CACHED_ICONS);

		// Churn 15 fast paths + 1 slow path while app_000..app_015 leave.
		let snap2 = make_snap(2, 16..79, Some(&slow_path));
		sync_once(&mut doc, &mut icons, &snap2, &mut granted);
		started_rx.recv_timeout(Duration::from_secs(5)).unwrap();

		// Retire slow_path while it is still Pending so app_080 evicts its
		// Pending slot before the worker completes.
		let snap3 = make_snap(3, 17..81, None);
		sync_once(&mut doc, &mut icons, &snap3, &mut granted);
		let _ = release_tx.send(());
		sync_settled(&mut doc, &mut icons, &snap3, &mut granted);

		assert_eq!(icons.len(), super::super::icons::MAX_CACHED_ICONS);
		assert!(granted.len() <= super::super::icons::MAX_CACHED_ICONS);
		assert!(icons.get(&slow_path).is_none());
		assert!(icons.get(Path::new(r"A:\bin\app_080.exe")).is_some());
		assert!(granted.contains_key(Path::new(r"A:\bin\app_080.exe")));

		// Select process past initial 64 capacity (app_080) and verify render.
		instance.event(&mut doc, &select(81)).unwrap();
		assert!(instance.enabled());
		assert_eq!(doc.query_all_in(owner, ".pr-fic.app").unwrap().len(), 1);
		instance.unmount(&mut doc).unwrap();
	}
}
