//! One plugin's host worker: the thread owning its host-context VM.
//!
//! The thread loads the plugin's `host` entry with the host API
//! (`tern.block`, `tern.lens`, `tern.on`, `tern.pane`, `tern.chrome`), reports
//! whether it loaded, then serves [`Msg`]s, due timers and ended processes and
//! requests until it is stopped (or, retired by a reload, until its last lens
//! capture ends). Retiring runs the plugin's `unload` handlers; the ends of
//! children an earlier VM of the plugin started reach its `process_exit`
//! handlers. What Lua asks for through a `cx` (renders, saves, exits, frames,
//! blobs, effects) is queued and applied after each call returns, so no handler
//! runs inside another. Widgets (`tern.chrome.widget`) render after the
//! call that registered them or asked for it (`tern.chrome.refresh`), and
//! reach the runtime's owner only when what they show changed.

use std::{
	cell::{Cell, RefCell},
	collections::HashMap,
	path::PathBuf,
	rc::Rc,
	sync::Arc,
	thread::JoinHandle,
	time::{Duration, Instant},
};

use flume::{Receiver, RecvTimeoutError, Sender};
use mlua::{
	AnyUserData, FromLuaMulti, Function, IntoLuaMulti, Lua, LuaSerdeExt, LuaString, MultiValue,
	Table, UserData, UserDataFields, UserDataMethods, Value,
};
use parking_lot::RwLock;
use serde_json::Value as Json;
use stencil_i18n::{Locale, active_locale, tr, with_locale};
use stencil_term::LENS_TICK;
use stencil_thread::{Builder, Qos, Wake};
use tern_lens::{Invocation, OutputLine, command::Command};
use tern_sdk::reconcile::Doc;

use super::{
	Filter, Filters, HostEvent, In, LensRun, LensSeed, Msg, Origin, Out, PaneInfo, Reopening,
	Shared, SpawnSpec, Target,
};
use crate::{
	api::json::{from_json, to_json},
	block::{
		self,
		input::{Input, Key},
	},
	catalog::{Catalog, Entry},
	clock::Member,
	effect::Effect,
	manifest::Package,
	vm::{Children, Context, Failure, Owner, ProcessExit, Profile, Setup, Vm},
	widget::{self, HostWidget, WidgetAction},
};

/// Most lens captures a worker keeps state for.
const LENS_STATES: usize = 256;

/// A `message` hook's answer `value` as it crosses to the window: its JSON,
/// or why it has none (a function, a cycle).
fn encode_answer(value: &Value) -> Result<String, String> {
	to_json(value)
		.map(|json| json.to_string())
		.map_err(|error| error.to_string())
}
/// The budget of a widget's `render`, a chrome formatter's in a window.
const RENDER: Duration = Duration::from_millis(4);
/// Most rounds of queued `cx` requests applied after one call (a view
/// calling `cx:render` would loop forever).
const QUEUE_ROUNDS: usize = 8;
/// Hooks `tern.on` accepts in the host context.
const HOOKS: [&str; 12] = [
	"spawn",
	"reopen",
	"command_started",
	"command_finished",
	"cwd",
	"title",
	"pane_exited",
	"process_exit",
	"widget_action",
	"message",
	"unload",
	"locale",
];
/// Block events a block's `event` handler hears (the rest are protocol
/// traffic: acks, resizes, theme and visibility changes, errors), and `send`
/// when its type lists that feature.
const USER_EVENTS: [&str; 11] = [
	"action", "select", "activate", "change", "input", "toggle", "focus", "edit", "undo", "scroll",
	"range",
];

/// A started worker thread.
pub(super) struct Spawned {
	/// Its channel.
	pub(super) tx:      Sender<Msg>,
	/// The filters it registered.
	pub(super) filters: Arc<Filters>,
	/// The thread.
	pub(super) thread:  JoinHandle<()>,
	/// Whether it loaded (with native codegen), or why not.
	pub(super) loaded:  Receiver<Result<bool, String>>,
}

/// Starts the worker of `package`, its data in `data`, its processes
/// joining `children`.
///
/// # Errors
/// When the thread cannot start.
pub(super) fn spawn(
	package: Package,
	entry: Entry,
	data: PathBuf,
	shared: Shared,
	children: Children,
) -> Result<Spawned, String> {
	let (tx, rx) = flume::unbounded();
	let (report, loaded) = flume::bounded(1);
	let filters = Arc::<Filters>::default();
	let poke = tx.clone();
	let flag = Arc::clone(&filters);
	let thread = Builder::new(format!("plugin {}", package.id()), Qos::User)
		.spawn(move || {
			let wake = Wake::new(move || {
				let _ = poke.send(Msg::Poke);
			});
			let locale = shared.locale.read().clone();
			let loaded = with_locale(locale, || {
				Worker::load(&package, entry, data, shared, wake, flag, &children)
			});
			match loaded {
				Ok(mut worker) => {
					let _ = report.send(Ok(worker.vm.jit()));
					with_locale(worker.vm.locale(), || worker.flush());
					worker.serve(&rx);
				},
				Err(error) => {
					let _ = report.send(Err(error));
				},
			}
		})
		.map_err(|e| tr!("host.worker_start", error = e.to_string()))?;
	Ok(Spawned { tx, filters, thread, loaded })
}

/// A request from Lua, applied after the call that made it.
enum Cmd {
	/// Re-render block `pane` (`cx:render`).
	Render(u64),
	/// Save block `pane` (`cx:save`).
	Save(u64),
	/// End block `pane` with a status (`cx:exit`).
	Exit(u64, i32),
	/// Raw frame ops for block `pane` (`cx:frame`).
	Frame(u64, Vec<Json>),
	/// A blob for block `pane` (`cx:blob`).
	Blob {
		/// The pane.
		pane: u64,
		/// Its id.
		id:   String,
		/// Its type.
		mime: String,
		/// Its bytes.
		data: Vec<u8>,
	},
	/// What block `pane` says it is doing, `None` clearing it (`cx:status`).
	Status(u64, Option<block::Status>),
	/// An effect for windows.
	Effect(Target, Effect),
	/// Input for a pane's pty (`tern.pane.write`).
	Write(u64, Vec<u8>),
}

/// What the host API's Lua callbacks share with the worker.
struct HostState {
	/// Block ids `plugin.toml` declares.
	declared_blocks: Vec<String>,
	/// Those of [`Self::declared_blocks`] a UI entry draws
	/// ([`Entry::block_ui`]): they publish a service `model`, not a `view`.
	ui_blocks:       Vec<String>,
	/// Lens ids `plugin.toml` declares.
	declared_lenses: Vec<String>,
	/// `tern.block.define`d block types.
	blocks:          RefCell<HashMap<String, Table>>,
	/// `tern.lens.define`d lenses.
	lenses:          RefCell<HashMap<String, Table>>,
	/// `tern.on` handlers, in registration order.
	hooks:           RefCell<Vec<(String, Function)>>,
	/// Requests waiting for the current call to return.
	queue:           RefCell<Vec<Cmd>>,
	/// The window whose input the worker is handling now.
	origin:          RefCell<Option<Origin>>,
	/// The filters handlers exist for.
	filters:         Arc<Filters>,
	/// What `tern.pane.list()` returns.
	panes:           Arc<RwLock<Vec<PaneInfo>>>,
	/// `tern.chrome.widget` widgets, in registration order.
	widgets:         RefCell<Vec<widget::Spec>>,
	/// A widget was registered or `tern.chrome.refresh` called since they
	/// last rendered.
	widgets_due:     Cell<bool>,
	/// A widget's `render` runs now (`tern.chrome.refresh` refuses).
	rendering:       Cell<bool>,
}

impl HostState {
	/// Queues `cmd`.
	fn push(&self, cmd: Cmd) {
		self.queue.borrow_mut().push(cmd);
	}

	/// Releases every Lua reference (before the VM closes).
	fn clear(&self) {
		self.blocks.borrow_mut().clear();
		self.lenses.borrow_mut().clear();
		self.hooks.borrow_mut().clear();
		self.queue.borrow_mut().clear();
		self.widgets.borrow_mut().clear();
	}

	/// The `tern.on` handlers of `name`.
	fn handlers(&self, name: &str) -> Vec<Function> {
		self
			.hooks
			.borrow()
			.iter()
			.filter(|(n, _)| n == name)
			.map(|(_, f)| f.clone())
			.collect()
	}
}

/// Installs the host API on `tern`.
fn install(lua: &Lua, tern: &Table, host: &Rc<HostState>) -> mlua::Result<()> {
	let block = lua.create_table()?;
	let h = Rc::clone(host);
	block.set(
		"define",
		lua.create_function(move |_, (id, def): (String, Table)| {
			if !h.declared_blocks.contains(&id) {
				return Err(mlua::Error::runtime(tr!(
					"host_api.undeclared_block",
					id = format!("{id:?}")
				)));
			}
			require_functions("tern.block.define", &id, &def, &[
				"init",
				if h.ui_blocks.contains(&id) {
					"model"
				} else {
					"view"
				},
			])?;
			block_options(&id, &def)?;
			h.blocks.borrow_mut().insert(id, def);
			Ok(())
		})?,
	)?;
	tern.set("block", block)?;

	let lens = lua.create_table()?;
	let h = Rc::clone(host);
	lens.set(
		"define",
		lua.create_function(move |_, (id, def): (String, Table)| {
			if !h.declared_lenses.contains(&id) {
				return Err(mlua::Error::runtime(tr!(
					"host_api.undeclared_lens",
					id = format!("{id:?}")
				)));
			}
			require_functions("tern.lens.define", &id, &def, &["open", "line", "finish", "view"])?;
			h.lenses.borrow_mut().insert(id, def);
			Ok(())
		})?,
	)?;
	tern.set("lens", lens)?;

	let h = Rc::clone(host);
	tern.set(
		"on",
		lua.create_function(move |_, (name, f): (String, Function)| {
			if !HOOKS.contains(&name.as_str()) {
				return Err(mlua::Error::runtime(tr!(
					"host_api.unknown_event",
					name = format!("{name:?}"),
					hooks = HOOKS.join(", ")
				)));
			}
			if let Some(filter) = Filter::named(&name) {
				h.filters.add(filter);
			}
			h.hooks.borrow_mut().push((name, f));
			Ok(())
		})?,
	)?;

	let pane = lua.create_table()?;
	let h = Rc::clone(host);
	pane.set(
		"write",
		lua.create_function(move |_, (pane, text): (u64, LuaString)| {
			h.push(Cmd::Write(pane, text.as_bytes().to_vec()));
			Ok(())
		})?,
	)?;
	let h = Rc::clone(host);
	pane.set(
		"list",
		lua.create_function(move |lua, ()| {
			let list = lua.create_table()?;
			for p in h.panes.read().iter() {
				let t = lua.create_table()?;
				t.set("pane", p.pane)?;
				t.set("cwd", p.cwd.as_deref())?;
				t.set("program", p.program.as_str())?;
				t.set("title", p.title.as_str())?;
				t.set("busy", p.busy)?;
				list.raw_push(t)?;
			}
			list.set_metatable(Some(lua.array_metatable()))?;
			Ok(list)
		})?,
	)?;
	tern.set("pane", pane)?;

	let chrome = lua.create_table()?;
	let h = Rc::clone(host);
	chrome.set(
		"widget",
		lua.create_function(move |lua, (id, spec): (String, Option<Table>)| {
			widget::check_id(&id)?;
			let spec = spec.map(|spec| widget::spec(lua, &id, &spec)).transpose()?;
			let mut widgets = h.widgets.borrow_mut();
			match spec {
				None => widgets.retain(|w| w.id != id),
				Some(spec) => match widgets.iter_mut().find(|w| w.id == spec.id) {
					Some(old) => *old = spec,
					None => widgets.push(spec),
				},
			}
			h.widgets_due.set(true);
			Ok(())
		})?,
	)?;
	let h = Rc::clone(host);
	chrome.set(
		"refresh",
		lua.create_function(move |_, ()| {
			if h.rendering.get() {
				return Err(mlua::Error::runtime(tr!("host_api.refresh_from_formatter")));
			}
			h.widgets_due.set(true);
			Ok(())
		})?,
	)?;
	tern.set("chrome", chrome)
}

/// Errors unless `def` has a function under each of `names`.
fn require_functions(api: &str, id: &str, def: &Table, names: &[&str]) -> mlua::Result<()> {
	for name in names {
		if !matches!(def.get::<Value>(*name)?, Value::Function(_)) {
			return Err(mlua::Error::runtime(tr!(
				"host_api.require_function",
				api = api,
				id = id,
				name = *name
			)));
		}
	}
	Ok(())
}

/// How block `id`'s surface opens, from `def.features`, `mode`, `chat` and
/// `font`; errors on the first bad one.
fn block_options(id: &str, def: &Table) -> mlua::Result<block::Options> {
	Ok(block::Options {
		features: block_features(id, def)?,
		mode:     block_mode(id, def)?,
		chat:     block_chat(id, def)?,
		font:     block_font(id, def)?,
	})
}

/// The hello features block `id` opts into with `def.features` (of
/// [`block::FEATURES`]); errors on another name or a non-list.
fn block_features(id: &str, def: &Table) -> mlua::Result<Vec<&'static str>> {
	let Some(list) = def.get::<Option<Table>>("features")? else {
		return Ok(Vec::new());
	};
	let mut out = Vec::new();
	for name in list.sequence_values::<String>() {
		let name = name?;
		let Some(&feature) = block::FEATURES.iter().find(|f| **f == name) else {
			return Err(mlua::Error::runtime(tr!(
				"host_api.block_feature",
				id = id,
				name = format!("{name:?}"),
				choices = block::FEATURES.join(", ")
			)));
		};
		if !out.contains(&feature) {
			out.push(feature);
		}
	}
	Ok(out)
}

/// The mode block `id`'s surface opens in with `def.mode` (of
/// [`block::MODES`]); `None` without one, an error on another value.
fn block_mode(id: &str, def: &Table) -> mlua::Result<Option<&'static str>> {
	let Some(name) = def.get::<Option<String>>("mode")? else {
		return Ok(None);
	};
	block::MODES
		.iter()
		.find(|m| **m == name)
		.copied()
		.map(Some)
		.ok_or_else(|| {
			mlua::Error::runtime(tr!(
				"host_api.block_mode",
				id = id,
				name = format!("{name:?}"),
				choices = block::MODES.join(", ")
			))
		})
}

/// Whether block `id`'s surface is a chat (`def.chat`); false without one,
/// an error on a value that is not a boolean.
fn block_chat(id: &str, def: &Table) -> mlua::Result<bool> {
	match def.get::<Value>("chat")? {
		Value::Nil => Ok(false),
		Value::Boolean(chat) => Ok(chat),
		other => {
			Err(mlua::Error::runtime(tr!("host_api.block_chat", id = id, kind = other.type_name())))
		},
	}
}

/// The face block `id`'s surface opens in with `def.font` (of
/// [`block::FONTS`]); `None` without one, an error on another value.
fn block_font(id: &str, def: &Table) -> mlua::Result<Option<&'static str>> {
	let Some(name) = def.get::<Option<String>>("font")? else {
		return Ok(None);
	};
	block::FONTS
		.iter()
		.find(|f| **f == name)
		.copied()
		.map(Some)
		.ok_or_else(|| {
			mlua::Error::runtime(tr!(
				"host_api.block_font",
				id = id,
				name = format!("{name:?}"),
				choices = block::FONTS.join(", ")
			))
		})
}

/// A `cx` whose `toast`/`open`/`copy` reach windows.
trait Effects {
	fn live(&self) -> mlua::Result<()> {
		Ok(())
	}
	/// Which windows.
	fn target(&self) -> Target;
	/// Where requests queue.
	fn host(&self) -> &HostState;

	/// Where `cx:open` acts: windows of key `window` when named, else the
	/// window whose input is being handled, else [`Effects::target`].
	fn open_target(&self, window: Option<String>) -> Target {
		let target = self.target();
		let pane = match target {
			Target::Pane(pane) => Some(pane),
			Target::Client { pane, .. } | Target::Window { pane, .. } => pane,
			Target::All => None,
		};
		if let Some(key) = window {
			return Target::Window { pane, key };
		}
		match self.host().origin.borrow().as_ref() {
			Some(origin) => Target::Client { pane, conn: origin.conn },
			None => target,
		}
	}
}

/// `cx:toast(level, text, sub?)`, `cx:open(target)`, `cx:copy(text)`.
fn effect_methods<T: Effects + 'static, M: UserDataMethods<T>>(methods: &mut M) {
	methods.add_method("toast", |_, this, (level, text, sub): (String, String, Option<String>)| {
		this.live()?;
		this
			.host()
			.push(Cmd::Effect(this.target(), Effect::Toast { level, text, sub }));
		Ok(())
	});
	methods.add_method("open", |_, this, (target, opts): (String, Option<Table>)| {
		this.live()?;
		let window = match opts {
			Some(opts) => opts.get::<Option<String>>("window")?,
			None => None,
		};
		this
			.host()
			.push(Cmd::Effect(this.open_target(window), Effect::Open(target)));
		Ok(())
	});
	methods.add_method("copy", |_, this, text: String| {
		this.live()?;
		this
			.host()
			.push(Cmd::Effect(this.target(), Effect::Copy(text)));
		Ok(())
	});
}

/// The `cx` of lenses and hooks.
struct EffectCx {
	/// Where effects go.
	target: Target,
	/// The worker's queue.
	host:   Rc<HostState>,
}

impl Effects for EffectCx {
	fn target(&self) -> Target {
		self.target.clone()
	}

	fn host(&self) -> &HostState {
		&self.host
	}
}

impl UserData for EffectCx {
	fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
		effect_methods(methods);
	}
}

/// The `cx` of a plugin block (valid for the block's life, so timer, process
/// and fetch callbacks may keep it).
struct BlockCx {
	live:   Rc<Cell<bool>>,
	/// Whether a UI entry draws it, so it has no surface for TSP frames.
	direct: bool,
	/// The pane.
	pane:   u64,
	/// Its working directory.
	cwd:    Option<String>,
	/// Its size in cells.
	dims:   Rc<Cell<(u16, u16)>>,
	/// The worker's queue.
	host:   Rc<HostState>,
}

impl Effects for BlockCx {
	fn live(&self) -> mlua::Result<()> {
		if self.live.get() {
			Ok(())
		} else {
			Err(mlua::Error::runtime("plugin pane instance was unmounted"))
		}
	}

	fn target(&self) -> Target {
		Target::Pane(self.pane)
	}

	fn host(&self) -> &HostState {
		&self.host
	}
}

impl UserData for BlockCx {
	fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
		fields.add_field_method_get("pane", |_, this| Ok(this.pane));
		fields.add_field_method_get("cwd", |_, this| Ok(this.cwd.clone()));
		fields.add_field_method_get("cols", |_, this| Ok(this.dims.get().0));
		fields.add_field_method_get("rows", |_, this| Ok(this.dims.get().1));
	}

	fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
		effect_methods(methods);
		methods.add_method("render", |_, this, ()| {
			this.live()?;
			this.host.push(Cmd::Render(this.pane));
			Ok(())
		});
		methods.add_method("save", |_, this, ()| {
			this.live()?;
			this.host.push(Cmd::Save(this.pane));
			Ok(())
		});
		methods.add_method("exit", |_, this, code: Option<i32>| {
			this.live()?;
			this.host.push(Cmd::Exit(this.pane, code.unwrap_or(0)));
			Ok(())
		});
		methods.add_method("frame", |_, this, ops: Value| {
			this.live()?;
			if this.direct {
				return Err(mlua::Error::runtime(
					"direct pane UI is changed by its UI program, not TSP frames",
				));
			}
			let Json::Array(ops) = to_json(&ops)? else {
				return Err(mlua::Error::runtime(tr!("host_api.frame_list")));
			};
			this.host.push(Cmd::Frame(this.pane, ops));
			Ok(())
		});
		methods.add_method("blob", |_, this, (bytes, mime): (LuaString, String)| {
			this.live()?;
			if this.direct {
				return Err(mlua::Error::runtime("TSP blobs require a surface block"));
			}
			let data = bytes.as_bytes().to_vec();
			let id = block::blob_id(&data);
			this
				.host
				.push(Cmd::Blob { pane: this.pane, id: id.clone(), mime, data });
			Ok(id)
		});
		methods.add_method("status", |_, this, (state, opts): (Option<String>, Option<Table>)| {
			this.live()?;
			let status = match state {
				Some(state) => Some(block_status(&state, opts.as_ref())?),
				None => None,
			};
			this.host.push(Cmd::Status(this.pane, status));
			Ok(())
		});
	}
}

/// The status `cx:status(state, opts)` reports; errors on an unknown state
/// or kind, a progress outside 0–100, or a `msg` OSC 7501 would discard.
fn block_status(state: &str, opts: Option<&Table>) -> mlua::Result<block::Status> {
	let fail = |what: String| mlua::Error::runtime(tr!("host_api.status", error = what));
	let state = block::STATES
		.iter()
		.find(|s| **s == state)
		.copied()
		.ok_or_else(|| {
			fail(tr!(
				"host_api.unknown_state",
				state = format!("{state:?}"),
				choices = block::STATES.join(", ")
			))
		})?;
	let Some(opts) = opts else {
		return Ok(block::Status { state, kind: None, progress: None, msg: None });
	};
	let kind = match opts.get::<Option<String>>("kind")? {
		Some(kind) => Some(
			block::BLOCKERS
				.iter()
				.find(|k| **k == kind)
				.copied()
				.ok_or_else(|| {
					fail(tr!(
						"host_api.unknown_kind",
						kind = format!("{kind:?}"),
						choices = block::BLOCKERS.join(", ")
					))
				})?,
		),
		None => None,
	};
	let progress = match opts.get::<Option<f64>>("progress")? {
		Some(progress) if (0.0..=100.0).contains(&progress) => Some(progress.round() as u8),
		Some(progress) => {
			return Err(fail(tr!("host_api.progress", progress = progress.to_string())));
		},
		None => None,
	};
	let msg = opts
		.get::<Option<String>>("msg")?
		.filter(|msg| !msg.is_empty());
	if let Some(msg) = &msg {
		if msg.len() > block::STATUS_MSG {
			return Err(fail(tr!(
				"host_api.status_size",
				bytes = msg.len().to_string(),
				limit = block::STATUS_MSG.to_string()
			)));
		}
		if msg.chars().any(char::is_control) {
			return Err(fail(tr!("host_api.status_multiline").into_owned()));
		}
	}
	Ok(block::Status { state, kind, progress, msg })
}

/// A running block.
struct Direct {
	epoch:   u64,
	clients: HashMap<u64, Client>,
	data:    Option<Json>,
}
type Browser = crate::replica::Hosted;

/// One browser connection's private VM and its capability lease.
struct Client {
	vm:     Browser,
	grants: Grants,
}

/// What a browser VM's capabilities hold: the lease (revoked when the
/// client goes: its connection left, its pane closed, the worker reloaded),
/// the broker's pump and whether a provider poked or published.
#[derive(Default)]
struct Grants {
	lease: Option<Rc<crate::replica::cap::Access>>,
	pump:  Option<Rc<dyn Fn()>>,
	news:  Arc<std::sync::atomic::AtomicBool>,
	stale: Rc<Cell<bool>>,
	wake:  Option<Rc<crate::replica::cap::Wake>>,
}
impl Drop for Grants {
	fn drop(&mut self) {
		if let Some(lease) = &self.lease {
			lease.revoke();
		}
	}
}
impl Grants {
	/// A VM for `bundle` reaching what the user approved of its declared
	/// capabilities, leased for `conn` and `pane` from the owner's broker
	/// (the native window's authorization, on the daemon's providers). The
	/// previous lease ends first.
	fn script(
		&mut self,
		shared: &Shared,
		wake: &Wake,
		plugin: &str,
		(pane, conn): (u64, u64),
		bundle: &crate::catalog::UiBundle,
	) -> Result<crate::replica::Script, String> {
		use crate::replica::cap::{Access, approval_key, authorize};
		if let Some(old) = self.lease.take() {
			old.revoke();
		}
		self.pump = None;
		self.wake = None;
		let approved = shared
			.approvals
			.read()
			.get(&approval_key(plugin, &bundle.name))
			.cloned()
			.unwrap_or_default();
		let names = authorize(&bundle.capabilities, &approved);
		let broker = shared.broker.read().clone();
		let Some(broker) = broker.filter(|_| !names.is_empty()) else {
			return crate::replica::Script::new(bundle);
		};
		let access = Access::new(plugin, bundle.name.clone(), conn, Some(pane), names);
		let (news, poke_wake) = (self.news.clone(), wake.clone());
		let out = shared.clone();
		let settings = shared.clone();
		let grant = broker(&access, super::BrokerCx {
			poke:  Arc::new(move || {
				news.store(true, std::sync::atomic::Ordering::Relaxed);
				poke_wake.wake();
			}),
			panes: Arc::clone(&shared.panes),
			copy:  Rc::new(move |text| out.push(vec![Out::Copy { conn, text }])),
			// No pane: a connection that left gets nothing, and no other
			// window of the pane does instead.
			set:   Rc::new(move |key, value: Json| {
				settings.push(vec![Out::Effects {
					to:      super::Target::Client { pane: None, conn },
					effects: vec![Effect::Setting { key, value: value.to_string() }],
				}]);
			}),
		});
		let vm = crate::replica::Script::with_caps(bundle, grant.caps.lease(access.clone()))?;
		let stale = self.stale.clone();
		let listen: Rc<crate::replica::cap::Wake> =
			Rc::new(move |_: Option<&mut stencil_ui::Document>| stale.set(true));
		vm.listen(listen.clone());
		self.wake = Some(listen);
		self.pump = grant.pump;
		self.lease = Some(access);
		Ok(vm)
	}
}

/// The UI entry block `b` of the worker's plugin draws with.
fn block_bundle<'a>(
	claims: &'a Catalog,
	b: Option<&Block>,
) -> Option<&'a crate::catalog::UiBundle> {
	let b = b?;
	let entry = claims.plugins.first()?;
	entry.block_ui(entry.blocks.iter().find(|t| t.id == b.id)?)
}
/// Why a browser's private VM runs.
#[derive(Clone, Copy)]
enum Trigger<'a> {
	/// A connection asked for the pane's image.
	Subscribe,
	/// The service published a model.
	Model,
	/// The browser's replica heard an event.
	Input(&'a crate::replica::UiEvent),
	/// The VM's timers came due.
	Tick,
	/// Its capabilities published (answered calls, subscribed revisions).
	Refresh,
	/// Its approvals or broker changed: lease anew and redraw from scratch.
	Regrant,
}

struct Block {
	live:    Rc<Cell<bool>>,
	/// Its id within the plugin.
	id:      String,
	/// Headless restricted replica for clients without Luau.
	direct:  Option<Direct>,
	/// Its `tern.block.define` table.
	def:     Table,
	/// Its Lua state.
	state:   Value,
	/// Its `cx`.
	cx:      AnyUserData,
	/// Its size in cells, shared with `cx`.
	dims:    Rc<Cell<(u16, u16)>>,
	/// The view last sent.
	view:    Doc,
	/// The last frame's sequence number.
	seq:     u64,
	/// The title last sent.
	title:   Option<String>,
	/// The state last saved, JSON.
	saved:   Option<String>,
	/// How its surface opens; `send` events reach it when the features list
	/// `send`.
	options: block::Options,
	/// Whether the record its last `cx:status` set goes when it ends (not
	/// `done` or `error`).
	passing: bool,
}

/// A lens capture's state.
struct LensState {
	/// The lens id.
	lens:     String,
	/// Its `tern.lens.define` table.
	def:      Table,
	/// Its Lua state.
	state:    Value,
	/// Its `cx`.
	cx:       AnyUserData,
	/// Whether the command finished (or the capture was rebuilt from a
	/// seed: no more lines come).
	finished: bool,
	/// When a view was last sent (or the capture opened), on the VM's clock.
	last:     Instant,
	/// Whether lines arrived since.
	pending:  bool,
	/// Last use, for eviction.
	used:     u64,
}

/// One plugin's worker.
struct Worker {
	/// The plugin id.
	plugin:         String,
	/// The plugin's catalog, for claiming rehydrated captures.
	claims:         Catalog,
	/// What the owner shares.
	shared:         Shared,
	/// The host API's state.
	host:           Rc<HostState>,
	/// Running blocks.
	blocks:         HashMap<u64, Block>,
	/// Lens captures by (pane, block).
	lenses:         HashMap<(u64, u32), LensState>,
	/// The last lens use stamp.
	used:           u64,
	/// Outputs of the current step.
	out:            Vec<Out>,
	/// Whether a reload replaced this worker.
	retired:        bool,
	/// Its place on the VM's clock, which wakes it at its next deadline.
	member:         Member,
	/// Its generation: a later worker of the plugin wins over its widgets.
	serial:         u64,
	/// The revision of the package's widget stylesheet.
	style_revision: Option<u64>,
	/// Whether it told the runtime its widgets yet (once after loading,
	/// even with none, so a reload's are what this version registered).
	told:           bool,
	/// Wakes the worker from any thread (capability pokes).
	wake:           Wake,
	/// The VM (dropped last).
	vm:             Vm,
}

impl Drop for Worker {
	fn drop(&mut self) {
		for pane in self.blocks.keys().copied().collect::<Vec<_>>() {
			self.take_block(pane);
		}
		self.lenses.clear();
		self.host.clear();
	}
}

impl Worker {
	/// Creates the VM (its processes joining `children`), installs the host
	/// API and runs the plugin's host entry; errors when it fails or leaves
	/// a declared block or lens undefined.
	fn load(
		package: &Package,
		entry: Entry,
		data: PathBuf,
		shared: Shared,
		wake: Wake,
		filters: Arc<Filters>,
		children: &Children,
	) -> Result<Self, String> {
		let member = shared.clock.join(wake.clone());
		let vm = Vm::new(Setup {
			context: Context::Host,
			owner: Owner::from(package),
			profile: Profile::Plugin,
			data,
			wake: wake.clone(),
			clock: shared.clock.clone(),
		})?;
		vm.set_locale(active_locale());
		vm.join(children);
		let manifest = &package.manifest;
		let host = Rc::new(HostState {
			declared_blocks: manifest.blocks.iter().map(|b| b.id.clone()).collect(),
			ui_blocks: entry
				.blocks
				.iter()
				.filter(|b| entry.block_ui(b).is_some())
				.map(|b| b.id.clone())
				.collect(),
			declared_lenses: manifest.lenses.iter().map(|l| l.id.clone()).collect(),
			blocks: RefCell::default(),
			lenses: RefCell::default(),
			hooks: RefCell::default(),
			queue: RefCell::default(),
			origin: RefCell::default(),
			filters,
			panes: Arc::clone(&shared.panes),
			widgets: RefCell::default(),
			widgets_due: Cell::new(false),
			rendering: Cell::new(false),
		});
		let serial = shared.generation();
		let worker = Self {
			plugin: package.id().to_owned(),
			claims: Catalog { plugins: vec![entry], ..Catalog::default() },
			shared,
			host,
			blocks: HashMap::new(),
			lenses: HashMap::new(),
			used: 0,
			out: Vec::new(),
			retired: false,
			member,
			serial,
			style_revision: widget::style_revision(&package.widget_css),
			told: false,
			wake,
			vm,
		};
		install(worker.vm.lua(), &worker.vm.api(), &worker.host).map_err(|e| e.to_string())?;
		if let Some(entry) = manifest.host.as_deref() {
			worker.vm.run(&package.path(entry))?;
		} else {
			// A service-less pane receives its declared kind and launch arguments.
			// No service code runs.
			for id in &worker.host.declared_blocks {
				let lua = worker.vm.lua();
				let kind = format!("{}.{}", package.id(), id);
				let def = (|| -> mlua::Result<Table> {
					let def = lua.create_table()?;
					def.set(
						"init",
						lua.create_function(move |lua, (_, args, _): (Value, Value, Value)| {
							let data = lua.create_table()?;
							data.set("kind", kind.as_str())?;
							data.set("args", args)?;
							Ok(data)
						})?,
					)?;
					def.set("model", lua.create_function(|_, (state, _): (Value, Value)| Ok(state))?)?;
					Ok(def)
				})()
				.map_err(|e| e.to_string())?;
				worker.host.blocks.borrow_mut().insert(id.clone(), def);
			}
		}
		for id in &worker.host.declared_blocks {
			if !worker.host.blocks.borrow().contains_key(id) {
				return Err(tr!("host.missing_block", id = id.as_str()));
			}
		}
		for id in &worker.host.declared_lenses {
			if !worker.host.lenses.borrow().contains_key(id) {
				return Err(tr!("host.missing_lens", id = id.as_str()));
			}
		}
		Ok(worker)
	}

	/// Serves until stopped, or retired with no capture left.
	///
	/// Its timers and lens ticks come due on the VM's clock: on real time it
	/// waits for the earliest; on a manual clock it tells the clock, which
	/// wakes it once it gets there, and tells the owner when that deadline
	/// came earlier or it ran what the clock made due. Hook pauses end in
	/// real time either way.
	fn serve(&mut self, rx: &Receiver<Msg>) {
		loop {
			if self.retired && !self.lenses.values().any(|l| !l.finished) {
				break;
			}
			self.publish_pauses();
			let due = [self.vm.next_deadline(), self.lens_deadline(), self.ui_deadline()]
				.into_iter()
				.flatten()
				.min();
			if self.member.publish(due) {
				self.shared.wake.wake();
			}
			let wait = [
				due.and_then(|at| self.vm.clock().wait(at)),
				self
					.vm
					.notice_deadline()
					.map(|at| at.saturating_duration_since(Instant::now())),
			]
			.into_iter()
			.flatten()
			.min();
			let msg = match wait {
				Some(wait) => rx.recv_timeout(wait),
				None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
			};
			if matches!(msg, Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected)) {
				break;
			}
			let locale = match &msg {
				Ok(Msg::SetLocale(locale)) => locale.clone(),
				_ => self.vm.locale(),
			};
			with_locale(locale, || self.step(msg));
		}
	}

	/// Applies a request and delivers pending callbacks on the worker's locale.
	fn step(&mut self, msg: Result<Msg, RecvTimeoutError>) {
		let mut synced = None;
		match msg {
			Ok(Msg::Retire(ack)) => {
				self.retired = true;
				for pane in self.blocks.keys().copied().collect::<Vec<_>>() {
					self.take_block(pane);
				}
				self.host.queue.borrow_mut().clear();
				self.unload();
				self.flush();
				let _ = ack.send(());
			},
			Ok(Msg::In(input)) => self.handle(input),
			Ok(Msg::SetLocale(locale)) => self.set_locale(locale),
			Ok(Msg::Sync(ack)) => synced = Some(ack),
			_ => {},
		}
		self.tick_ui();
		for ready in self.vm.ready() {
			let Some(ready) = self.vm.unpaused(ready) else {
				continue;
			};
			let args = MultiValue::from_vec(ready.args);
			let _: Option<()> = self.call(ready.hook, Target::All, &ready.func, args);
		}
		for exit in self.vm.exits() {
			self.process_exit(&exit);
		}
		self.tick_lenses();
		self.flush();
		if let Some(ack) = synced {
			let _ = ack.send(());
		}
	}

	/// Updates the VM, notifies the plugin and renders its open surfaces again.
	fn set_locale(&mut self, locale: Locale) {
		let prev = self.vm.locale();
		if locale == prev {
			return;
		}
		let handlers = self.host.handlers("locale");
		let ev = (!handlers.is_empty()).then(|| {
			let table = self.vm.lua().create_table()?;
			table.set("locale", locale.tag())?;
			table.set("prev", prev.tag())?;
			table.set("dir", locale.direction().as_attr())?;
			Ok::<_, mlua::Error>(table)
		});
		self.vm.set_locale(locale);
		if let Some(Ok(ev)) = ev {
			for f in handlers {
				let _: Option<()> = self.call("locale", Target::All, &f, ev.clone());
			}
		}
		let now = self.vm.locale();
		for (&pane, b) in &self.blocks {
			if b.title.is_none()
				&& let Some(ty) = self.claims.plugins[0]
					.blocks
					.iter()
					.find(|ty| ty.id == b.id)
			{
				let title = ty.localized_title_for(&now);
				if title != ty.localized_title_for(&prev) {
					let mut bytes = Vec::new();
					block::title(&mut bytes, title);
					self.out.push(Out::PaneBytes { pane, bytes });
				}
			}
		}
		for pane in self.blocks.keys().copied().collect::<Vec<_>>() {
			self.render(pane);
		}
		self.host.widgets_due.set(true);
	}

	/// Runs the `unload` handlers: a reload replaces the plugin, or it was
	/// turned off.
	fn unload(&self) {
		let handlers = self.host.handlers("unload");
		if handlers.is_empty() {
			return;
		}
		let cx = EffectCx { target: Target::All, host: Rc::clone(&self.host) };
		let Ok(cx) = self.vm.lua().create_userdata(cx) else {
			return;
		};
		for f in handlers {
			let _: Option<()> = self.call("unload", Target::All, &f, cx.clone());
		}
	}

	/// Runs the `process_exit` handlers on `exit`, the end of a child an
	/// earlier VM of the plugin started.
	fn process_exit(&self, exit: &ProcessExit) {
		let handlers = self.host.handlers("process_exit");
		if handlers.is_empty() {
			tracing::debug!(plugin = self.plugin, pid = exit.pid, "no process_exit handler");
			return;
		}
		let lua = self.vm.lua();
		let made = (|| {
			let cx =
				lua.create_userdata(EffectCx { target: Target::All, host: Rc::clone(&self.host) })?;
			Ok::<_, mlua::Error>((exit.table(lua)?, cx))
		})();
		let Ok((table, cx)) = made else {
			return;
		};
		for f in handlers {
			let _: Option<()> =
				self.call("process_exit", Target::All, &f, (table.clone(), cx.clone()));
		}
	}

	/// After a hook paused or resumed (the VM logs it), tells the runtime
	/// which hooks are paused now, for `tern plugin list`.
	fn publish_pauses(&self) {
		if self.vm.notices().is_empty() || self.retired {
			return;
		}
		let paused = self.vm.paused();
		let mut all = self.shared.paused.lock();
		if paused.is_empty() {
			all.remove(&self.plugin);
		} else {
			all.insert(self.plugin.clone(), paused);
		}
	}

	/// Calls `f` with `args` as the package's hook `hook` (a lens, an event):
	/// with a `target` pane it pauses per pane when the package has UI
	/// entries; a failure is logged and toasted to `target`.
	fn call<R: FromLuaMulti>(
		&self,
		hook: &str,
		target: Target,
		f: &Function,
		args: impl IntoLuaMulti,
	) -> Option<R> {
		self.call_scoped(!self.claims.plugins[0].ui.is_empty(), hook, target, f, args)
	}

	/// [`Self::call`] for hook `hook` of the block in `pane`: a UI block's
	/// (`direct`) pauses per pane, a `view` block's per block type.
	fn call_block<R: FromLuaMulti>(
		&self,
		direct: bool,
		hook: &str,
		pane: u64,
		f: &Function,
		args: impl IntoLuaMulti,
	) -> Option<R> {
		self.call_scoped(direct, hook, Target::Pane(pane), f, args)
	}

	fn call_scoped<R: FromLuaMulti>(
		&self,
		per_pane: bool,
		hook: &str,
		target: Target,
		f: &Function,
		args: impl IntoLuaMulti,
	) -> Option<R> {
		let budget = self.vm.context().budget();
		let scoped;
		let hook = if per_pane && let Target::Pane(pane) = &target {
			scoped = format!("{hook}#{pane}");
			scoped.as_str()
		} else {
			hook
		};
		match self.vm.call(hook, budget, |_| f.call::<R>(args)) {
			Ok(r) => Some(r),
			Err(failure) => {
				self.fail(&failure, target);
				None
			},
		}
	}

	/// Reports a failed call.
	fn fail(&self, failure: &Failure, target: Target) {
		if failure.disabled {
			tracing::debug!(plugin = self.plugin, hook = failure.hook, "paused plugin hook skipped");
			return;
		}
		tracing::warn!(
			plugin = self.plugin,
			hook = failure.hook,
			error = failure.message,
			"plugin handler failed"
		);
		let (text, sub) = failure.toast(self.claims.plugins[0].localized_name());
		self.host.push(Cmd::Effect(target, Effect::Toast {
			level: "error".into(),
			text,
			sub: Some(sub),
		}));
	}

	/// Reports a bad value a handler returned.
	fn bad_value(&self, hook: &str, error: &str, target: Target) {
		self.fail(
			&Failure {
				hook:     hook.to_owned(),
				message:  error.to_owned(),
				tripped:  false,
				disabled: false,
			},
			target,
		);
	}

	/// Handles one request.
	fn handle(&mut self, input: In) {
		match input {
			In::UiSubscribe { pane, conn } => self.browser_frame(pane, conn, Trigger::Subscribe),
			In::UiInput { pane, input, origin } => {
				if self
					.blocks
					.get(&pane)
					.and_then(|b| b.direct.as_ref())
					.is_some_and(|d| d.epoch == input.epoch)
				{
					let conn = origin.as_ref().map(|o| o.conn);
					self.host.origin.replace(origin);
					if input.headless {
						if let Some(conn) = conn {
							self.browser_frame(pane, conn, Trigger::Input(&input.event));
						}
					} else {
						self.service_event(pane, &input.event);
					}
					self.host.origin.replace(None);
				}
			},
			In::UiDisconnect(conn) => {
				// Dropping a client revokes its lease.
				for b in self.blocks.values_mut() {
					if let Some(d) = &mut b.direct {
						d.clients.remove(&conn);
					}
				}
			},
			In::UiRegrant => {
				let all: Vec<(u64, u64)> = self
					.blocks
					.iter()
					.filter_map(|(&pane, b)| Some((pane, b.direct.as_ref()?)))
					.flat_map(|(pane, d)| d.clients.keys().map(move |&conn| (pane, conn)))
					.collect();
				for (pane, conn) in all {
					self.browser_frame(pane, conn, Trigger::Regrant);
				}
			},
			In::BlockStart { pane, epoch, launch, cols, rows } => {
				self.start_block(pane, epoch, launch, (cols, rows));
			},
			In::BlockInput { pane, input, origin } => {
				self.host.origin.replace(origin);
				for item in input {
					match item {
						Input::Key(key) => self.block_key(pane, &key),
						Input::Event(event) => self.block_event(pane, &event),
						Input::Canvas(_) => {},
					}
				}
				self.host.origin.replace(None);
			},
			In::BlockResize { pane, cols, rows } => {
				let Some(b) = self.blocks.get(&pane) else {
					return;
				};
				b.dims.set((cols, rows));
				let (id, state, cx) = (b.id.clone(), b.state.clone(), b.cx.clone());
				// The view may read `cx.cols`/`cx.rows`: it renders again either
				// way; only a `resize` handler can change the state to save.
				match b.def.get::<Function>("resize") {
					Ok(f) => {
						let _: Option<()> = self.call_block(
							b.direct.is_some(),
							&format!("{id}.resize"),
							pane,
							&f,
							(state, cols, rows, cx),
						);
						self.after(pane);
					},
					Err(_) => self.render(pane),
				}
			},
			In::BlockPaste { pane, text } => {
				let key = Key { name: "paste".into(), text: Some(text), ..Key::default() };
				self.block_key(pane, &key);
			},
			In::BlockClear { pane } => self.clear_block(pane),
			In::BlockStop { pane } => {
				self.take_block(pane);
			},
			In::LensOpen { pane, block, run } => self.lens_open(pane, block, &run),
			In::LensLine { pane, block, line } => self.lens_line(pane, block, &line),
			In::LensFinish { pane, block, status } => self.lens_finish(pane, block, status),
			In::LensDrop { pane, block } => {
				self.lenses.remove(&(pane, block));
			},
			In::LensEvent { pane, block, event, rehydrate, origin } => {
				self.host.origin.replace(origin);
				self.lens_event(pane, block, &event, rehydrate.as_ref());
				self.host.origin.replace(None);
			},
			In::Hook(event) => self.hook(&event),
			In::WidgetAction { action, origin } => {
				self.host.origin.replace(origin);
				self.widget_action(&action);
				self.host.origin.replace(None);
			},
			In::Message { ticket, data, origin } => {
				self.host.origin.replace(origin);
				self.message(ticket, &data);
				self.host.origin.replace(None);
			},
			In::Spawn { spec, reply } => self.spawn(spec, &reply),
			In::Reopen { reopening, reply } => self.reopen(reopening, &reply),
		}
	}

	/// Starts a new block instance in `pane`.
	fn start_block(&mut self, pane: u64, epoch: u64, launch: super::BlockLaunch, dims: (u16, u16)) {
		self.take_block(pane);
		let super::BlockLaunch { kind, args, state, cwd } = launch;
		let kind = kind.as_str();
		let id = kind.split_once('.').map_or(kind, |(_, id)| id).to_owned();
		let ty = self.claims.plugins[0].blocks.iter().find(|ty| ty.id == id);
		let title = ty.map_or(id.as_str(), crate::catalog::BlockType::localized_title);
		let def = self.host.blocks.borrow().get(&id).cloned();
		// Checked by `tern.block.define`; a later change to the table may break
		// it.
		let options = def
			.as_ref()
			.and_then(|def| block_options(&id, def).ok())
			.unwrap_or_default();
		let direct = self.host.ui_blocks.contains(&id);
		if !direct {
			let bytes = block::start(&block::Start {
				plugin: &self.plugin,
				block: &id,
				title,
				options: &options,
			});
			self.out.push(Out::PaneBytes { pane, bytes });
		}
		let Some(def) = def else {
			self.end_block(pane, direct, 1, Some(&tr!("host.no_block", kind = kind)));
			return;
		};
		let lua = self.vm.lua();
		let dims = Rc::new(Cell::new(dims));
		let live = Rc::new(Cell::new(true));
		let made = (|| {
			let cx = lua.create_userdata(BlockCx {
				live: live.clone(),
				direct,
				pane,
				cwd,
				dims: Rc::clone(&dims),
				host: Rc::clone(&self.host),
			})?;
			let args = from_json(lua, &Json::from(args))?;
			let saved_json = state
				.as_deref()
				.and_then(|s| serde_json::from_str::<Json>(s).ok());
			let saved = match &saved_json {
				Some(json) => from_json(lua, json)?,
				None => Value::Nil,
			};
			let init: Function = def.get("init")?;
			Ok::<_, mlua::Error>((cx, args, saved, saved_json, init))
		})();
		let (cx, args, saved, saved_json, init) = match made {
			Ok(made) => made,
			Err(error) => {
				self.end_block(pane, direct, 1, Some(&error.to_string()));
				return;
			},
		};
		let hook = if direct {
			format!("{id}.{pane}.init")
		} else {
			format!("{id}.init")
		};
		let budget = self.vm.context().budget();
		let state = match self
			.vm
			.call(&hook, budget, |_| init.call::<Value>((cx.clone(), args, saved)))
		{
			Ok(state) => state,
			Err(failure) => {
				live.set(false);
				self.fail(&failure, Target::Pane(pane));
				self.end_block(pane, direct, 1, Some(&failure.message));
				return;
			},
		};
		self.blocks.insert(pane, Block {
			live,
			id,
			def,
			state,
			cx,
			dims,
			direct: direct.then(|| Direct { epoch, clients: Default::default(), data: None }),
			view: Doc::default(),
			seq: 0,
			title: None,
			saved: saved_json.map(|j| j.to_string()),
			options,
			passing: false,
		});
		self.after(pane);
	}

	/// Clears block `pane`'s screen and scrollback. An inline surface is
	/// anchored in them, so it opens again and gets the whole view.
	fn clear_block(&mut self, pane: u64) {
		let Some(b) = self.blocks.get_mut(&pane) else {
			return;
		};
		if b.direct.is_some() {
			self.render(pane);
			return;
		}
		if !b.options.inline() {
			self
				.out
				.push(Out::PaneBytes { pane, bytes: block::CLEAR.to_vec() });
			return;
		}
		let ty = self.claims.plugins[0]
			.blocks
			.iter()
			.find(|ty| ty.id == b.id);
		let title = ty.map_or(b.id.as_str(), crate::catalog::BlockType::localized_title);
		let mut bytes = Vec::new();
		block::open(&mut bytes, &block::Start {
			plugin: &self.plugin,
			block: &b.id,
			title,
			options: &b.options,
		});
		b.view = Doc::default();
		self.out.push(Out::PaneBytes { pane, bytes });
		self.render(pane);
	}

	/// Ends block `pane` with `status`, printing `error` first; `direct` when
	/// a UI entry draws it, so no surface closes.
	fn end_block(&mut self, pane: u64, direct: bool, status: i32, error: Option<&str>) {
		let mut bytes = Vec::new();
		let ended = self.take_block(pane);
		// Its record goes as a program's does when it exits; `done` and
		// `error` stay to be seen. The pane's own exit drops it too, but
		// these bytes may reach the pane after the exit does.
		if ended.as_ref().is_some_and(|b| b.passing) {
			block::status(&mut bytes, &self.plugin, None);
		}
		// An inline surface stays as the dead pane's transcript, as a
		// program's does when it exits.
		if !direct {
			block::close(&mut bytes, error, ended.is_some_and(|b| b.options.inline()));
		} else if let Some(error) = error {
			bytes.extend_from_slice(error.as_bytes());
		}
		self.out.push(Out::PaneBytes { pane, bytes });
		self.out.push(Out::PaneExit { pane, status });
		self.shared.router.block_exited(pane, status);
	}

	/// A key for block `pane`.
	fn block_key(&mut self, pane: u64, key: &Key) {
		let Some(b) = self.blocks.get(&pane) else {
			return;
		};
		let Ok(f) = b.def.get::<Function>("key") else {
			return;
		};
		let (id, state, cx) = (b.id.clone(), b.state.clone(), b.cx.clone());
		let direct = b.direct.is_some();
		let Ok(table) = key_table(self.vm.lua(), key) else {
			return;
		};
		let handled: Option<Value> =
			self.call_block(direct, &format!("{id}.key"), pane, &f, (state, table, cx));
		// `false` says the key changed nothing: no render, no save.
		if !matches!(handled, Some(Value::Boolean(false))) {
			self.after(pane);
		}
	}

	/// A TSP event for block `pane`.
	fn block_event(&mut self, pane: u64, event: &Json) {
		let name = event.get("ev").and_then(Json::as_str).unwrap_or_default();
		let Some(b) = self.blocks.get(&pane) else {
			return;
		};
		let sends = || name == "send" && b.options.features.contains(&"send");
		if b.direct.is_some() || !(USER_EVENTS.contains(&name) || sends()) {
			return;
		}
		let Ok(f) = b.def.get::<Function>("event") else {
			return;
		};
		let (id, state, cx) = (b.id.clone(), b.state.clone(), b.cx.clone());
		let Ok(ev) = from_json(self.vm.lua(), event) else {
			return;
		};
		if !self.name_sender(&ev) {
			return;
		}
		let _: Option<()> = self.call_block(false, &format!("{id}.event"), pane, &f, (state, ev, cx));
		self.after(pane);
	}

	/// Sets event table `ev`'s `window` and `client` to the window key and
	/// the connection whose input is being handled, when known; false when
	/// they cannot be set.
	fn name_sender(&self, ev: &Value) -> bool {
		match (ev, self.host.origin.borrow().as_ref()) {
			(Value::Table(t), Some(origin)) => {
				t.set("window", origin.window.as_str()).is_ok() && t.set("client", origin.conn).is_ok()
			},
			_ => true,
		}
	}

	/// What follows every block handler: a render and a save.
	fn after(&mut self, pane: u64) {
		self.render(pane);
		self.save(pane);
	}

	/// Sends block `pane`'s view changes and title.
	fn render(&mut self, pane: u64) {
		let Some(b) = self.blocks.get(&pane) else {
			return;
		};
		let (id, def, state, cx) = (b.id.clone(), b.def.clone(), b.state.clone(), b.cx.clone());
		let target = Target::Pane(pane);
		if b.direct.is_some() {
			let hook = format!("{id}.{pane}.model");
			if let Ok(f) = def.get::<Function>("model")
				&& let Some(data) =
					self.call_block::<Value>(true, &hook, pane, &f, (state.clone(), cx.clone()))
			{
				match to_json(&data) {
					Ok(data) => self.render_direct(pane, data),
					Err(error) => self.bad_value(&hook, &error.to_string(), target),
				}
			}
			if let Ok(f) = def.get::<Function>("title")
				&& let Some(Some(title)) = self.call_block::<Option<String>>(
					true,
					&format!("{id}.{pane}.title"),
					pane,
					&f,
					state,
				)
				&& let Some(b) = self.blocks.get_mut(&pane)
				&& b.title.as_ref() != Some(&title)
			{
				let mut bytes = Vec::new();
				block::title(&mut bytes, &title);
				b.title = Some(title);
				self.out.push(Out::PaneBytes { pane, bytes });
			}
			return;
		}
		let Ok(view_fn) = def.get::<Function>("view") else {
			return;
		};
		let hook = format!("{id}.view");
		let Some(view) = self.call_block::<Value>(false, &hook, pane, &view_fn, (state.clone(), cx))
		else {
			return;
		};
		let next = match to_json(&view)
			.map_err(|e| e.to_string())
			.and_then(|j| Doc::from_json(&j).map_err(|e| e.to_string()))
		{
			Ok(next) => next,
			Err(error) => {
				self.bad_value(&hook, &error, target);
				return;
			},
		};
		let title = match def.get::<Function>("title") {
			Ok(f) => self
				.call_block::<Option<String>>(false, &format!("{id}.title"), pane, &f, state)
				.flatten(),
			Err(_) => None,
		};
		let Some(b) = self.blocks.get_mut(&pane) else {
			return;
		};
		let ops = b.view.ops(&next, block::SURFACE);
		if !ops.is_empty() {
			b.seq += 1;
			self
				.out
				.push(Out::SurfaceFrame { pane, frame: block::frame(b.seq, ops) });
		}
		b.view = next;
		if title.is_some() && title != b.title {
			let mut bytes = Vec::new();
			block::title(&mut bytes, title.as_deref().unwrap_or_default());
			b.title = title;
			self.out.push(Out::PaneBytes { pane, bytes });
		}
	}

	fn render_direct(&mut self, pane: u64, data: Json) {
		let Some(bundle) = block_bundle(&self.claims, self.blocks.get(&pane)) else {
			return;
		};
		let Some(b) = self.blocks.get_mut(&pane) else {
			return;
		};
		let Some(d) = b.direct.as_mut() else { return };
		if d.data.as_ref() == Some(&data) {
			return;
		}
		d.data = Some(data.clone());
		let frame = crate::replica::Frame {
			headless: false,
			plugin: self.plugin.clone(),
			bundle: bundle.hash.clone(),
			epoch: d.epoch,
			base: b.seq,
			revision: self.shared.generation(),
			data,
			ops: Vec::new(),
		};
		b.seq = frame.revision;
		{
			let mut blocks = self.shared.router.0.blocks.lock();
			let Some(record) = blocks.get_mut(&pane) else {
				return;
			};
			if record.epoch != Some(d.epoch) {
				return;
			}
			record.checkpoint = Some(crate::replica::Frame { base: 0, ..frame.clone() });
		}
		self.out.push(Out::UiFrame { pane, frame });
		// Native-only panes allocate no headless VM and never compute a second
		// UI.
		for conn in d.clients.keys().copied().collect::<Vec<_>>() {
			self.browser_frame(pane, conn, Trigger::Model);
		}
	}

	/// Run a browser connection's private VM and send it what changed. Only
	/// a subscription creates the VM; it lives until the connection leaves.
	fn browser_frame(&mut self, pane: u64, conn: u64, why: Trigger<'_>) {
		let Some(bundle) = block_bundle(&self.claims, self.blocks.get(&pane)) else {
			return;
		};
		let Some(d) = self.blocks.get_mut(&pane).and_then(|b| b.direct.as_mut()) else {
			return;
		};
		let Some(data) = d.data.as_ref() else { return };
		if !matches!(why, Trigger::Subscribe) && !d.clients.contains_key(&conn) {
			return;
		}
		let clock = self.vm.clock();
		let Client { vm: b, grants } = d.clients.entry(conn).or_insert_with(|| Client {
			vm:     Browser::new(clock.clone()),
			grants: Grants::default(),
		});
		let (shared, wake, plugin) = (&self.shared, &self.wake, self.plugin.as_str());
		let make = || grants.script(shared, wake, plugin, (pane, conn), bundle);
		let step = match why {
			_ if b.revision() == 0 => b.open(make, data),
			Trigger::Regrant => b.open(make, data),
			Trigger::Subscribe => b.resync(),
			Trigger::Model => b.model(data),
			Trigger::Input(ev) => b.input(ev, make, data),
			Trigger::Tick => b.tick(),
			Trigger::Refresh => b.refresh(),
		};
		if step.reset || matches!(why, Trigger::Model) || !step.ops.is_empty() {
			let revision = self.shared.generation();
			let base = b.commit(step.reset, revision);
			self.out.push(Out::UiReplica {
				pane,
				conn,
				frame: crate::replica::Frame {
					headless: true,
					plugin: self.plugin.clone(),
					bundle: bundle.hash.clone(),
					epoch: d.epoch,
					base,
					revision,
					data: data.clone(),
					ops: step.ops,
				},
			});
		}
		for ev in step.sent {
			self.service_event(pane, &ev);
		}
	}

	/// The earliest timer of any browser's private VM.
	fn ui_deadline(&self) -> Option<Instant> {
		self
			.blocks
			.values()
			.filter_map(|b| b.direct.as_ref())
			.flat_map(|d| d.clients.values())
			.filter_map(|c| c.vm.due())
			.min()
	}

	/// Run the browser VMs whose timers came due on the VM's clock.
	fn tick_ui(&mut self) {
		let due: Vec<(u64, u64)> = self
			.blocks
			.iter()
			.filter_map(|(&pane, b)| Some((pane, b.direct.as_ref()?)))
			.flat_map(|(pane, d)| {
				d.clients
					.iter()
					.filter(|(_, c)| c.vm.is_due())
					.map(move |(&conn, _)| (pane, conn))
			})
			.collect();
		for (pane, conn) in due {
			self.browser_frame(pane, conn, Trigger::Tick);
		}
		// Providers poked from their threads publish here, on the VM's own;
		// what they published is read on the turn after.
		let mut pumps: Vec<Rc<dyn Fn()>> = Vec::new();
		let mut stale: Vec<(u64, u64)> = Vec::new();
		for d in self.blocks.values().filter_map(|b| b.direct.as_ref()) {
			for c in d.clients.values() {
				if c
					.grants
					.news
					.swap(false, std::sync::atomic::Ordering::Relaxed)
					&& let Some(pump) = &c.grants.pump
				{
					pumps.push(pump.clone());
				}
			}
		}
		for pump in pumps {
			pump();
		}
		for (&pane, b) in &self.blocks {
			let Some(d) = &b.direct else { continue };
			stale.extend(
				d.clients
					.iter()
					.filter(|(_, c)| c.grants.stale.replace(false))
					.map(|(&conn, _)| (pane, conn)),
			);
		}
		for (pane, conn) in stale {
			self.browser_frame(pane, conn, Trigger::Refresh);
		}
	}

	fn service_event(&mut self, pane: u64, ev: &crate::replica::UiEvent) {
		let Some(b) = self.blocks.get(&pane) else {
			return;
		};
		let Ok(f) = b.def.get::<Function>("event") else {
			return;
		};
		let lua = self.vm.lua();
		let made = (|| -> mlua::Result<Table> {
			let t = ev.table(lua)?;
			if let Some(o) = self.host.origin.borrow().as_ref() {
				// The table is frozen for the script; the host adds the
				// sender before handing it over.
				t.set_readonly(false);
				t.raw_set("window", o.window.as_str())?;
				t.raw_set("client", o.conn)?;
				t.set_readonly(true);
			}
			Ok(t)
		})();
		let (id, state, cx) = (b.id.clone(), b.state.clone(), b.cx.clone());
		let ev = match made {
			Ok(ev) => ev,
			Err(error) => {
				self.bad_value("event", &error.to_string(), Target::Pane(pane));
				return;
			},
		};
		let _: Option<()> = self.call_block(true, &format!("{id}.event"), pane, &f, (state, ev, cx));
		self.after(pane);
	}

	/// End both halves' resources before recycling the pane or unloading its
	/// package.
	fn take_block(&mut self, pane: u64) -> Option<Block> {
		let mut b = self.blocks.remove(&pane)?;
		if let Some(d) = &mut b.direct {
			d.clients.clear();
		}
		if let Ok(f) = b.def.get::<Function>("unmount") {
			let _: Option<()> = self.call_block(
				b.direct.is_some(),
				&format!("{}.{pane}.unmount", b.id),
				pane,
				&f,
				(b.state.clone(), b.cx.clone()),
			);
		}
		b.live.set(false);
		Some(b)
	}

	/// Runs block `pane`'s `save`; sends the state when it changed.
	fn save(&mut self, pane: u64) {
		let Some(b) = self.blocks.get(&pane) else {
			return;
		};
		let Ok(f) = b.def.get::<Function>("save") else {
			return;
		};
		let (id, state) = (b.id.clone(), b.state.clone());
		let hook = format!("{id}.save");
		let Some(value) = self.call_block::<Value>(b.direct.is_some(), &hook, pane, &f, state) else {
			return;
		};
		let json = match to_json(&value) {
			Ok(json) => json.to_string(),
			Err(error) => {
				self.bad_value(&hook, &error.to_string(), Target::Pane(pane));
				return;
			},
		};
		let Some(b) = self.blocks.get_mut(&pane) else {
			return;
		};
		if b.saved.as_deref() == Some(json.as_str()) {
			return;
		}
		b.saved = Some(json.clone());
		self.shared.router.block_saved(pane, &json);
		self.out.push(Out::PaneState { pane, state: json });
	}

	/// The next stamp for a lens use.
	const fn stamp(&mut self) -> u64 {
		self.used += 1;
		self.used
	}

	/// Opens a capture of lens `run.lens` in block `block` of `pane`.
	fn lens_open(&mut self, pane: u64, block: u32, run: &LensRun) {
		let def = self.host.lenses.borrow().get(&run.lens).cloned();
		let Some(def) = def else {
			tracing::debug!(plugin = self.plugin, lens = run.lens, "capture of an undefined lens");
			return;
		};
		let lua = self.vm.lua();
		let made = (|| {
			let cx = lua.create_userdata(EffectCx {
				target: Target::Pane(pane),
				host:   Rc::clone(&self.host),
			})?;
			let t = lua.create_table()?;
			t.set("line", run.line.as_str())?;
			t.set("typed", run.typed.as_str())?;
			t.set("cwd", run.cwd.as_deref())?;
			t.set("program", run.program.as_str())?;
			t.set("args", from_json(lua, &Json::from(run.args.clone()))?)?;
			Ok::<_, mlua::Error>((cx, t, def.get::<Function>("open")?))
		})();
		let Ok((cx, table, open)) = made else {
			return;
		};
		let hook = format!("{}.open", run.lens);
		let Some(state) = self.call::<Value>(&hook, Target::Pane(pane), &open, (table, cx.clone()))
		else {
			return;
		};
		let used = self.stamp();
		self.lenses.insert((pane, block), LensState {
			lens: run.lens.clone(),
			def,
			state,
			cx,
			finished: false,
			last: self.vm.clock().now(),
			pending: false,
			used,
		});
		if self.lenses.len() > LENS_STATES {
			let victim = self
				.lenses
				.iter()
				.min_by_key(|(_, l)| (!l.finished, l.used))
				.map(|(k, _)| *k);
			if let Some(victim) = victim {
				self.lenses.remove(&victim);
			}
		}
	}

	/// Feeds a line to the capture in block `block` of `pane`.
	fn lens_line(&mut self, pane: u64, block: u32, line: &OutputLine) {
		let used = self.stamp();
		let Some(l) = self.lenses.get_mut(&(pane, block)) else {
			return;
		};
		l.used = used;
		l.pending = true;
		let (lens, def, state) = (l.lens.clone(), l.def.clone(), l.state.clone());
		let Ok(f) = def.get::<Function>("line") else {
			return;
		};
		let Ok(table) = line_table(self.vm.lua(), line) else {
			return;
		};
		let _: Option<()> =
			self.call(&format!("{lens}.line"), Target::Pane(pane), &f, (state, table));
	}

	/// Finishes the capture in block `block` of `pane` and sends its view.
	fn lens_finish(&mut self, pane: u64, block: u32, status: i32) {
		let Some(l) = self.lenses.get_mut(&(pane, block)) else {
			return;
		};
		l.finished = true;
		let (lens, def, state) = (l.lens.clone(), l.def.clone(), l.state.clone());
		if let Ok(f) = def.get::<Function>("finish") {
			let _: Option<()> =
				self.call(&format!("{lens}.finish"), Target::Pane(pane), &f, (state, status));
		}
		self.lens_view(pane, block);
	}

	/// Runs a lens block's `event` (re-running the lens from `seed` when this
	/// worker has no state for it) and sends its view.
	fn lens_event(&mut self, pane: u64, block: u32, event: &str, seed: Option<&LensSeed>) {
		if !self.lenses.contains_key(&(pane, block)) {
			let Some(seed) = seed else {
				tracing::debug!(plugin = self.plugin, pane, block, "lens event without state or seed");
				return;
			};
			self.rehydrate(pane, block, seed);
		}
		let used = self.stamp();
		let Some(l) = self.lenses.get_mut(&(pane, block)) else {
			return;
		};
		l.used = used;
		let (lens, def, state, cx) = (l.lens.clone(), l.def.clone(), l.state.clone(), l.cx.clone());
		let ev = match serde_json::from_str::<Json>(event) {
			Ok(json) => from_json(self.vm.lua(), &json),
			Err(error) => {
				tracing::debug!(plugin = self.plugin, %error, "malformed lens event");
				return;
			},
		};
		let Ok(ev) = ev else {
			return;
		};
		if !self.name_sender(&ev) {
			return;
		}
		if let Ok(f) = def.get::<Function>("event") {
			let _: Option<()> =
				self.call(&format!("{lens}.event"), Target::Pane(pane), &f, (state, ev, cx));
		}
		self.lens_view(pane, block);
	}

	/// Re-runs the lens claiming `seed`'s command over its raw output.
	fn rehydrate(&mut self, pane: u64, block: u32, seed: &LensSeed) {
		let invocation = Invocation { line: &seed.line, typed: &seed.typed, cwd: None };
		let Some(cmd) = Command::parse(&invocation) else {
			return;
		};
		let Some(claim) = self.claims.claim(&cmd) else {
			return;
		};
		let lens = claim.split_once('.').map_or(claim.as_str(), |(_, l)| l);
		let mut run = LensRun::new(lens, &invocation, &cmd);
		run.cwd.clone_from(&seed.cwd);
		self.lens_open(pane, block, &run);
		for line in stencil_term::output_lines(&seed.raw, seed.cols) {
			self.lens_line(pane, block, &line);
		}
		if let Some(exit) = seed.exit {
			let Some(l) = self.lenses.get(&(pane, block)) else {
				return;
			};
			let (def, state) = (l.def.clone(), l.state.clone());
			if let Ok(f) = def.get::<Function>("finish") {
				let _: Option<()> =
					self.call(&format!("{lens}.finish"), Target::Pane(pane), &f, (state, exit));
			}
		}
		if let Some(l) = self.lenses.get_mut(&(pane, block)) {
			l.finished = true;
			l.pending = false;
		}
	}

	/// Sends the view of the capture in block `block` of `pane`.
	fn lens_view(&mut self, pane: u64, block: u32) {
		let Some(l) = self.lenses.get_mut(&(pane, block)) else {
			return;
		};
		l.last = self.vm.clock().now();
		l.pending = false;
		let (lens, def, state) = (l.lens.clone(), l.def.clone(), l.state.clone());
		let Ok(f) = def.get::<Function>("view") else {
			return;
		};
		let hook = format!("{lens}.view");
		let Some(value) = self.call::<Value>(&hook, Target::Pane(pane), &f, state) else {
			return;
		};
		let view = match &value {
			Value::Nil => None,
			value => match to_json(value) {
				Ok(json) => Some(json),
				Err(error) => {
					self.bad_value(&hook, &error.to_string(), Target::Pane(pane));
					return;
				},
			},
		};
		self.out.push(Out::LensView { pane, block, view });
	}

	/// When the next coalesced lens view is due, on the VM's clock.
	fn lens_deadline(&self) -> Option<Instant> {
		self
			.lenses
			.values()
			.filter(|l| l.pending && !l.finished)
			.map(|l| l.last + LENS_TICK)
			.min()
	}

	/// Sends the views of running captures whose tick came.
	fn tick_lenses(&mut self) {
		let now = self.vm.clock().now();
		let due: Vec<(u64, u32)> = self
			.lenses
			.iter()
			.filter(|(_, l)| l.pending && !l.finished && now >= l.last + LENS_TICK)
			.map(|(k, _)| *k)
			.collect();
		for (pane, block) in due {
			self.lens_view(pane, block);
		}
	}

	/// Runs the `tern.on` handlers of `event`.
	fn hook(&self, event: &HostEvent) {
		let handlers = self.host.handlers(event.name());
		if handlers.is_empty() {
			return;
		}
		let target = Target::Pane(event.pane());
		let lua = self.vm.lua();
		let made = (|| {
			let cx = lua
				.create_userdata(EffectCx { target: target.clone(), host: Rc::clone(&self.host) })?;
			Ok::<_, mlua::Error>((event_table(lua, event)?, cx))
		})();
		let Ok((table, cx)) = made else {
			return;
		};
		for f in handlers {
			let _: Option<()> =
				self.call(event.name(), target.clone(), &f, (table.clone(), cx.clone()));
		}
	}

	/// Runs the `widget_action` handlers on `action`, a click on a button of
	/// one of the plugin's widget cards: `{widget, row, act, window?}`, their
	/// effects going to the window it came from when known.
	fn widget_action(&self, action: &WidgetAction) {
		let handlers = self.host.handlers("widget_action");
		if handlers.is_empty() {
			let widget = action.widget.as_str();
			tracing::debug!(plugin = self.plugin, widget, "no widget_action handler");
			return;
		}
		let target = match self.host.origin.borrow().as_ref() {
			Some(origin) => Target::Client { pane: None, conn: origin.conn },
			None => Target::All,
		};
		let lua = self.vm.lua();
		let made = (|| {
			let ev = lua.create_table()?;
			ev.set("widget", action.widget.as_str())?;
			ev.set("row", action.row.as_str())?;
			ev.set("act", action.act.as_str())?;
			ev.set("value", action.value)?;
			let cx = lua
				.create_userdata(EffectCx { target: target.clone(), host: Rc::clone(&self.host) })?;
			Ok::<_, mlua::Error>((Value::Table(ev), cx))
		})();
		let Ok((ev, cx)) = made else {
			return;
		};
		if !self.name_sender(&ev) {
			return;
		}
		for f in handlers {
			let _: Option<()> =
				self.call("widget_action", target.clone(), &f, (ev.clone(), cx.clone()));
		}
	}

	/// Runs the `message` hooks on `data` (JSON), a message from the
	/// plugin's window half (`cx.hosts:send`, its call `ticket`): `{data,
	/// window?}` with `ev:reply(value)`, their effects going to that window.
	/// The first hook to return a value other than nil, or to call
	/// `ev:reply` (then or later, after a process or a timer), answers it
	/// ([`Out::Answer`]); later answers are dropped. With no hook, the
	/// window hears at once that nothing listens.
	fn message(&self, ticket: u64, data: &str) {
		let conn = self.host.origin.borrow().as_ref().map(|origin| origin.conn);
		let answered = Rc::new(Cell::new(false));
		let answer: Rc<dyn Fn(Result<String, String>)> = {
			let (shared, answered) = (self.shared.clone(), Rc::clone(&answered));
			Rc::new(move |result| {
				if !answered.replace(true) {
					shared.push(vec![Out::Answer { conn, ticket, result }]);
				}
			})
		};
		let handlers = self.host.handlers("message");
		if handlers.is_empty() {
			tracing::debug!(plugin = self.plugin, "no message handler");
			answer(Err(format!("plugin {} has no `message` handler on this host", self.plugin)));
			return;
		}
		let target = match conn {
			Some(conn) => Target::Client { pane: None, conn },
			None => Target::All,
		};
		let lua = self.vm.lua();
		let made = (|| {
			let value: Json = serde_json::from_str(data).map_err(mlua::Error::external)?;
			let ev = lua.create_table()?;
			ev.set("data", from_json(lua, &value)?)?;
			let reply = Rc::clone(&answer);
			ev.set(
				"reply",
				lua.create_function(move |_, (_ev, value): (Value, Value)| {
					reply(encode_answer(&value));
					Ok(())
				})?,
			)?;
			let cx = lua
				.create_userdata(EffectCx { target: target.clone(), host: Rc::clone(&self.host) })?;
			Ok::<_, mlua::Error>((Value::Table(ev), cx))
		})();
		let (ev, cx) = match made {
			Ok(made) => made,
			Err(error) => return answer(Err(error.to_string())),
		};
		if !self.name_sender(&ev) {
			return answer(Err(String::from("the message reached no window")));
		}
		for f in handlers {
			let value: Option<Value> =
				self.call("message", target.clone(), &f, (ev.clone(), cx.clone()));
			if let Some(value) = value.filter(|v| !v.is_nil()) {
				answer(encode_answer(&value));
			}
			if answered.get() {
				break;
			}
		}
	}

	/// Runs the `spawn` filters on `spec` and replies with the result.
	fn spawn(&self, mut spec: SpawnSpec, reply: &Sender<SpawnSpec>) {
		for f in self.host.handlers("spawn") {
			let Ok(table) = spec_table(self.vm.lua(), &spec) else {
				break;
			};
			match self.call::<Value>("spawn", Target::All, &f, table) {
				Some(Value::Table(t)) => match spec_from(&t, &spec) {
					Ok(filtered) => spec = filtered,
					Err(error) => self.bad_value("spawn", &error.to_string(), Target::All),
				},
				Some(Value::Nil) | None => {},
				Some(other) => self.bad_value(
					"spawn",
					&tr!("host.spawn_result", kind = other.type_name()),
					Target::All,
				),
			}
		}
		let _ = reply.send(spec);
	}

	/// Runs the `reopen` filters on `reopening` and replies with the result:
	/// a non-blank one-line string replaces its `command`.
	fn reopen(&self, mut reopening: Reopening, reply: &Sender<Reopening>) {
		let target = Target::Pane(reopening.pane);
		for f in self.host.handlers("reopen") {
			let Ok(table) = reopening_table(self.vm.lua(), &reopening) else {
				break;
			};
			match self.call::<Value>("reopen", target.clone(), &f, table) {
				Some(Value::String(s)) => match s.to_str() {
					Ok(command)
						if !command.trim().is_empty() && !command.chars().any(char::is_control) =>
					{
						command.clone_into(&mut reopening.command);
					},
					_ => self.bad_value("reopen", &tr!("host.reopen_blank"), target.clone()),
				},
				Some(Value::Nil) | None => {},
				Some(other) => self.bad_value(
					"reopen",
					&tr!("host.reopen_result", kind = other.type_name()),
					target.clone(),
				),
			}
		}
		let _ = reply.send(reopening);
	}

	/// Renders the widgets when due, then applies queued `cx` requests
	/// (render failures among them), and hands the step's outputs over.
	fn flush(&mut self) {
		for _ in 0..QUEUE_ROUNDS {
			self.publish_widgets();
			let cmds = std::mem::take(&mut *self.host.queue.borrow_mut());
			if cmds.is_empty() {
				break;
			}
			for cmd in cmds {
				self.apply(cmd);
			}
		}
		let left = std::mem::take(&mut *self.host.queue.borrow_mut());
		if !left.is_empty() {
			tracing::warn!(
				plugin = self.plugin,
				dropped = left.len(),
				"plugin keeps re-rendering; requests dropped"
			);
		}
		self.shared.push(std::mem::take(&mut self.out));
	}

	/// Renders every widget and tells the runtime what they show, when one
	/// was registered or `tern.chrome.refresh` called since the last time
	/// (and once after loading). A retired worker's widgets are its
	/// successor's to tell.
	fn publish_widgets(&mut self) {
		if self.retired || (self.told && !self.host.widgets_due.get()) {
			return;
		}
		self.host.widgets_due.set(false);
		self.told = true;
		let specs = self.host.widgets.borrow().clone();
		let widgets = specs
			.into_iter()
			.map(|spec| {
				let view = self.render_widget(&spec);
				HostWidget {
					plugin: self.plugin.clone(),
					id: spec.id,
					name: spec.name,
					description: spec.description,
					icon: spec.icon,
					styles: spec.styles.into_iter().map(str::to_owned).collect(),
					style_revision: self.style_revision,
					view,
				}
			})
			.collect();
		self.shared.set_widgets(&self.plugin, self.serial, widgets);
	}

	/// Widget `spec`'s `render` result, under a chrome formatter's budget;
	/// `None` when nil or failing (a failure toasts every window).
	fn render_widget(&self, spec: &widget::Spec) -> Option<widget::WidgetView> {
		let hook = format!("widget {}", spec.id);
		self.host.rendering.set(true);
		let result = self
			.vm
			.call(&hook, RENDER, |_| widget::view(spec.render.call::<Value>(())?));
		self.host.rendering.set(false);
		match result {
			Ok(view) => view,
			Err(failure) => {
				self.fail(&failure, Target::All);
				None
			},
		}
	}

	/// Applies one `cx` request.
	fn apply(&mut self, cmd: Cmd) {
		match cmd {
			Cmd::Render(pane) => self.after(pane),
			Cmd::Save(pane) => self.save(pane),
			Cmd::Exit(pane, status) => {
				if let Some(b) = self.blocks.get(&pane) {
					self.end_block(pane, b.direct.is_some(), status, None);
				}
			},
			Cmd::Frame(pane, ops) => {
				if let Some(b) = self.blocks.get_mut(&pane) {
					b.seq += 1;
					self
						.out
						.push(Out::SurfaceFrame { pane, frame: block::raw_frame(b.seq, ops) });
				}
			},
			Cmd::Blob { pane, id, mime, data } => {
				if self.blocks.contains_key(&pane) {
					let mut bytes = Vec::new();
					block::blob(&mut bytes, &id, &mime, &data);
					self.out.push(Out::PaneBytes { pane, bytes });
				}
			},
			Cmd::Status(pane, status) => {
				if let Some(b) = self.blocks.get_mut(&pane) {
					b.passing = status.as_ref().is_some_and(|s| !s.lasts());
					let mut bytes = Vec::new();
					block::status(&mut bytes, &self.plugin, status.as_ref());
					self.out.push(Out::PaneBytes { pane, bytes });
				}
			},
			Cmd::Effect(to, effect) => match self.out.last_mut() {
				Some(Out::Effects { to: last, effects }) if *last == to => effects.push(effect),
				_ => self.out.push(Out::Effects { to, effects: vec![effect] }),
			},
			Cmd::Write(pane, bytes) => self.out.push(Out::PaneWrite { pane, bytes }),
		}
	}
}

/// `key` as `{name, text?, ctrl, alt, shift, meta}`.
fn key_table(lua: &Lua, key: &Key) -> mlua::Result<Table> {
	let t = lua.create_table()?;
	t.set("name", key.name.as_str())?;
	t.set("text", key.text.as_deref())?;
	t.set("ctrl", key.ctrl)?;
	t.set("alt", key.alt)?;
	t.set("shift", key.shift)?;
	t.set("meta", key.meta)?;
	Ok(t)
}

/// `line` as `{text, links = {{from, to, href}}}` (1-based, inclusive byte
/// offsets).
fn line_table(lua: &Lua, line: &OutputLine) -> mlua::Result<Table> {
	let t = lua.create_table()?;
	t.set("text", line.text.as_str())?;
	let links = lua.create_table()?;
	for (range, href) in &line.links {
		let l = lua.create_table()?;
		l.set("from", range.start + 1)?;
		l.set("to", range.end)?;
		l.set("href", href.as_str())?;
		links.raw_push(l)?;
	}
	links.set_metatable(Some(lua.array_metatable()))?;
	t.set("links", links)?;
	Ok(t)
}

/// `event`'s payload table.
fn event_table(lua: &Lua, event: &HostEvent) -> mlua::Result<Table> {
	let t = lua.create_table()?;
	t.set("pane", event.pane())?;
	match event {
		HostEvent::CommandStarted { line, cwd, .. } => {
			t.set("line", line.as_str())?;
			t.set("cwd", cwd.as_deref())?;
		},
		HostEvent::CommandFinished { line, status, took_ms, .. } => {
			t.set("line", line.as_str())?;
			t.set("status", *status)?;
			t.set("took_ms", *took_ms)?;
		},
		HostEvent::Cwd { path, .. } => t.set("path", path.as_str())?,
		HostEvent::Title { title, .. } => t.set("title", title.as_str())?,
		HostEvent::PaneExited { status, .. } => t.set("status", *status)?,
	}
	Ok(t)
}

/// `spec` as `{program, args, cwd?, env = {NAME = value}}`.
fn spec_table(lua: &Lua, spec: &SpawnSpec) -> mlua::Result<Table> {
	let t = lua.create_table()?;
	t.set("program", spec.program.as_str())?;
	t.set("args", from_json(lua, &Json::from(spec.args.clone()))?)?;
	t.set("cwd", spec.cwd.as_deref())?;
	let env = lua.create_table()?;
	for (k, v) in &spec.env {
		env.set(k.as_str(), v.as_str())?;
	}
	t.set("env", env)?;
	Ok(t)
}

/// `reopening` as `{pane, cwd, shell, agent, session, how, command, line?}`.
fn reopening_table(lua: &Lua, reopening: &Reopening) -> mlua::Result<Table> {
	let t = lua.create_table()?;
	t.set("pane", reopening.pane)?;
	t.set("cwd", reopening.cwd.as_str())?;
	t.set("shell", reopening.shell.as_str())?;
	t.set("agent", reopening.agent)?;
	t.set("session", reopening.session.as_str())?;
	t.set("how", reopening.how)?;
	t.set("command", reopening.command.as_str())?;
	t.set("line", reopening.line.as_deref())?;
	Ok(t)
}

/// The spec a `spawn` filter returned: variables keep `old`'s order, new ones
/// follow sorted.
fn spec_from(t: &Table, old: &SpawnSpec) -> mlua::Result<SpawnSpec> {
	let program: Option<String> = t.get("program")?;
	let args: Option<Vec<String>> = t.get("args")?;
	let cwd: Option<String> = t.get("cwd")?;
	let mut vars: HashMap<String, String> = HashMap::new();
	if let Some(env) = t.get::<Option<Table>>("env")? {
		for pair in env.pairs::<String, String>() {
			let (k, v) = pair?;
			vars.insert(k, v);
		}
	}
	let mut env: Vec<(String, String)> = old
		.env
		.iter()
		.filter_map(|(k, _)| vars.remove(k).map(|v| (k.clone(), v)))
		.collect();
	let mut added: Vec<(String, String)> = vars.into_iter().collect();
	added.sort();
	env.extend(added);
	Ok(SpawnSpec {
		program: program.unwrap_or_else(|| old.program.clone()),
		args: args.unwrap_or_else(|| old.args.clone()),
		cwd,
		env,
	})
}
