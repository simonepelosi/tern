//! Picker sheets over ACP data (← Hermes `models.tsx` / `sessions.tsx`):
//! a select config option's values (thought levels, modes), the session
//! modes, every config option (`/config`), stored sessions, agents and the
//! prompts sent before (Ctrl+R).
//! Typing searches; ↑/↓ move; Enter picks; Esc closes. A scoped sessions
//! picker flips between the chat's folder and every folder on Tab.
//!
//! The models open as omp's model switcher: a sheet rising from the
//! composer, the search leading the list, and the thought level on a
//! slider at its foot (←/→): the highlighted model's levels where the agent
//! tells them ([`Level`]). A level moved there is set after the picked
//! model, once the agent agreed to it ([`Effect::SwitchModel`]); on the
//! current model (Enter, or Esc) it is set alone.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use stencil_acp::{acp, ext::legacy};
use tern_sdk::{Key, Node, ui};

use crate::{
	Launch, Target,
	config::current_name,
	msg::Msg,
	overlay::{Action, Effect, Feed, ModelChoice, Overlay, Scope, Step},
	search,
};

/// The model switcher's thinking slider.
mod level;
/// The prompt selector used to rewind a chat.
mod rewind;

pub use level::Level;

/// The key of the sessions picker (fed pages of `session/list`).
pub const SESSIONS: &str = "sessions";
/// The key of the settings picker (fed updated config options).
pub const CONFIG: &str = "config";

/// What picking a row does.
#[derive(Clone, Debug)]
enum Pick {
	/// Sets select option `.0` to value `.1`.
	Value(acp::SessionConfigId, acp::SessionConfigValueId),
	/// Flips boolean option `.0` (now `.1`).
	Flip(acp::SessionConfigId, bool),
	/// Opens the values of a select option.
	Values(Box<acp::SessionConfigOption>),
	/// Opens the model switcher over the model option `.0` with the thinking
	/// slider `.1`.
	Models(Box<(acp::SessionConfigOption, Option<Level>)>),
	/// Switches to a mode.
	Mode(acp::SessionModeId),
	/// Switches to a model (the model switcher).
	Model(ModelChoice),
	/// Opens a stored session in its folder, with its additional roots.
	Session {
		/// The session.
		id:       acp::SessionId,
		/// Its folder, when the agent reported one.
		cwd:      Option<PathBuf>,
		/// Its additional workspace roots.
		add_dirs: Vec<PathBuf>,
	},
	/// Leaves for another agent.
	Agent(Target),
	/// Puts a prompt sent before in the composer.
	Prompt(String),
	/// Rewinds to just before a transcript entry.
	Rewind(usize),
	/// The row that's already current: closes (the model switcher sets a
	/// level its slider moved to).
	Nothing,
}

/// One row.
struct Row {
	/// The picker item id.
	id:     String,
	/// Its label.
	label:  String,
	/// A second line or column.
	detail: Option<String>,
	/// The group it's listed under.
	group:  Option<String>,
	/// Column facts (`when`).
	facts:  Map<String, Value>,
	/// The row's tooltip.
	title:  Option<String>,
	/// What picking it does.
	pick:   Pick,
}

/// Where the picker's rows come from.
#[derive(PartialEq, Eq)]
enum Source {
	/// Fixed at open.
	Fixed,
	/// Pages of `session/list`; `start` when opened by `--sessions`, so Esc
	/// means a new session.
	Sessions {
		/// The next page's cursor.
		next:    Option<String>,
		/// A page was asked for.
		loading: bool,
		/// Opened at startup.
		start:   bool,
	},
}

/// A picker sheet.
pub struct Picker {
	/// The overlay key.
	key:         String,
	/// The heading.
	title:       String,
	/// The heading's icon.
	icon:        &'static str,
	/// What the rows are called.
	noun:        String,
	/// The search field's placeholder.
	placeholder: String,
	/// `rows` or `cards`.
	layout:      &'static str,
	/// The primary action's label.
	verb:        &'static str,
	/// The rows.
	rows:        Vec<Row>,
	/// The current row's id.
	current:     Option<String>,
	/// The search.
	query:       String,
	/// The highlighted row's id.
	selected:    Option<String>,
	/// Where rows come from.
	source:      Source,
	/// A failure to show instead of rows.
	error:       Option<String>,
	/// Rows can be deleted; the note follows the confirm's question.
	delete_note: Option<String>,
	/// The row whose delete awaits confirmation.
	confirm:     Option<String>,
	/// The row whose confirmed delete awaits `Feed::Deleted` or
	/// `Feed::Failed`: it can't be picked or deleted again meanwhile.
	deleting:    Option<String>,
	/// A short notice under the heading (a refused delete).
	notice:      Option<String>,
	/// The sessions listed, when Tab flips it (`None`: no scope action).
	scope:       Option<Scope>,
	/// The chat's folder: in [`Scope::All`] rows elsewhere show theirs.
	folder:      Option<PathBuf>,
	/// Drawn as omp's model switcher: rising from the composer, the search
	/// leading the list, no action bar.
	switcher:    bool,
	/// The model switcher's thinking slider.
	level:       Option<Level>,
}

impl Picker {
	/// An empty picker.
	fn new(key: &str, title: impl Into<String>, icon: &'static str, noun: &'static str) -> Self {
		let noun = stencil_i18n::tr!(noun);
		Self {
			key: key.to_owned(),
			title: title.into(),
			icon,
			placeholder: stencil_i18n::tr!("overlays_picker.search", noun = &noun),
			noun: noun.into_owned(),
			layout: "rows",
			verb: "overlays_picker.verb_switch",
			rows: Vec::new(),
			current: None,
			query: String::new(),
			selected: None,
			source: Source::Fixed,
			error: None,
			delete_note: None,
			confirm: None,
			deleting: None,
			notice: None,
			scope: None,
			folder: None,
			switcher: false,
			level: None,
		}
	}

	/// An empty model switcher with the thinking slider `level`.
	fn switcher(title: impl Into<String>, level: Option<Level>) -> Self {
		let mut picker = Self::new("models", title, "cpu", "overlays_picker.noun_models");
		picker.switcher = true;
		picker.level = level;
		picker
	}

	/// Lists `select`'s values (under their groups), each picked as `pick`
	/// says, the current one marked.
	fn listing(
		mut self,
		select: &acp::SessionConfigSelect,
		pick: impl Fn(&acp::SessionConfigSelectOption) -> Pick,
	) -> Self {
		let mut push = |o: &acp::SessionConfigSelectOption, group: Option<&str>| {
			self.rows.push(Row {
				id:     o.value.0.to_string(),
				label:  o.name.clone(),
				detail: o.description.clone(),
				group:  group.map(str::to_owned),
				facts:  Map::new(),
				title:  None,
				pick:   pick(o),
			});
		};
		match &select.options {
			acp::SessionConfigSelectOptions::Ungrouped(list) => {
				for o in list {
					push(o, None);
				}
			},
			acp::SessionConfigSelectOptions::Grouped(groups) => {
				for g in groups {
					for o in &g.options {
						push(o, Some(&g.name));
					}
				}
			},
			_ => {},
		}
		self.mark_current(select.current_value.0.to_string());
		self
	}

	/// Lists `scope`'s sessions and offers the other scope on Tab
	/// ([`Effect::SessionScope`]).
	pub const fn scoped(mut self, scope: Scope) -> Self {
		self.scope = Some(scope);
		self
	}

	/// Opens with `query` in its search field.
	pub fn searching(mut self, query: String) -> Self {
		self.query = query;
		self
	}

	/// The chat's folder `cwd`: rows of other folders show theirs (home
	/// relative) while every folder is listed.
	pub fn in_folder(mut self, cwd: impl Into<PathBuf>) -> Self {
		self.folder = Some(cwd.into());
		self
	}

	/// Tab: lists the other scope, starting over from its first page.
	fn flip_scope(&mut self) -> Step {
		let Some(scope) = self.scope.map(Scope::other) else {
			return Step::Stay;
		};
		let Source::Sessions { next, loading, .. } = &mut self.source else {
			return Step::Stay;
		};
		*next = None;
		*loading = true;
		self.scope = Some(scope);
		self.rows.clear();
		self.selected = None;
		self.error = None;
		self.confirm = None;
		self.deleting = None;
		self.notice = None;
		Step::Run(Effect::SessionScope(scope))
	}

	/// Sessions can be deleted (Backspace or Delete on an empty query, with a
	/// confirm); `note` follows "Delete “title”?".
	pub fn deletable(mut self, note: impl Into<String>) -> Self {
		self.delete_note = Some(note.into());
		self
	}

	/// Backspace on the highlighted row: asks to confirm its delete, or
	/// refuses the open session.
	fn ask_delete(&mut self) -> Step {
		if self.delete_note.is_none() {
			return Step::Stay;
		}
		let Some(id) = self
			.selected
			.clone()
			.filter(|id| self.rows.iter().any(|r| r.id == *id))
		else {
			return Step::Stay;
		};
		if self.deleting.as_ref() == Some(&id) {
			return Step::Stay;
		}
		if self.current.as_ref() == Some(&id) {
			self.notice = Some(
				stencil_i18n::tr!(
					"overlays_picker.the_open_session_can_t_be_deleted_start_a_new_one_first"
				)
				.into_owned(),
			);
			return Step::Stay;
		}
		self.confirm = Some(id);
		Step::Stay
	}

	/// The confirmed delete.
	fn delete(&mut self) -> Step {
		let Some(id) = self.confirm.take() else {
			return Step::Stay;
		};
		match self.rows.iter().find(|r| r.id == id).map(|r| &r.pick) {
			Some(Pick::Session { id: session, .. }) => {
				let step = Step::Run(Effect::DeleteSession(session.clone()));
				self.deleting = Some(id);
				step
			},
			_ => Step::Stay,
		}
	}

	/// The values of select option `option`.
	pub fn values(option: &acp::SessionConfigOption) -> Option<Self> {
		let acp::SessionConfigKind::Select(select) = &option.kind else {
			return None;
		};
		let (key, icon, noun) = match option.category {
			Some(acp::SessionConfigOptionCategory::Mode) => {
				("modes", "list", "overlays_picker.noun_modes")
			},
			_ => ("values", "settings", "overlays_picker.noun_values"),
		};
		let id = &option.id;
		Some(
			Self::new(key, option.name.clone(), icon, noun)
				.listing(select, |o| Pick::Value(id.clone(), o.value.clone())),
		)
	}

	/// The model switcher over model option `option`'s values with the thinking
	/// slider `level`.
	pub fn models(option: &acp::SessionConfigOption, level: Option<Level>) -> Option<Self> {
		let acp::SessionConfigKind::Select(select) = &option.kind else {
			return None;
		};
		let id = &option.id;
		Some(Self::switcher(option.name.clone(), level).listing(select, |o| {
			if o.value == select.current_value {
				Pick::Nothing
			} else {
				Pick::Model(ModelChoice::Config(id.clone(), o.value.clone()))
			}
		}))
	}

	/// The model switcher over the legacy `models` state (Gemini, Qwen,
	/// `OpenCode`, Grok's `modelState`), the current one marked; picking
	/// another sets it through `session/set_model`. `level` is its thinking
	/// slider.
	pub fn legacy_models(models: &legacy::Models, level: Option<Level>) -> Self {
		let mut picker =
			Self::switcher(stencil_i18n::tr!("overlays_picker.title_models").into_owned(), level);
		picker.rows = models
			.available
			.iter()
			.map(|m| Row {
				id:     m.id.clone(),
				label:  m.name.clone(),
				detail: m.description.clone(),
				group:  None,
				facts:  Map::new(),
				title:  None,
				pick:   if m.id == models.current {
					Pick::Nothing
				} else {
					Pick::Model(ModelChoice::Legacy(m.id.clone()))
				},
			})
			.collect();
		picker.mark_current(models.current.clone());
		picker
	}

	/// The session modes.
	pub fn modes(modes: &acp::SessionModeState) -> Self {
		let mut picker = Self::new(
			"modes",
			stencil_i18n::tr!("overlays_picker.title_modes").into_owned(),
			"list",
			"overlays_picker.noun_modes",
		);
		picker.rows = modes
			.available_modes
			.iter()
			.map(|m| Row {
				id:     m.id.0.to_string(),
				label:  m.name.clone(),
				detail: m.description.clone(),
				group:  None,
				facts:  Map::new(),
				title:  None,
				pick:   Pick::Mode(m.id.clone()),
			})
			.collect();
		picker.mark_current(modes.current_mode_id.0.to_string());
		picker
	}

	/// Every config option: a boolean flips, a select opens its values, the
	/// model's with the thinking slider `level`.
	pub fn config(options: &[acp::SessionConfigOption], level: Option<&Level>) -> Self {
		let mut picker = Self::new(
			CONFIG,
			stencil_i18n::tr!("overlays_picker.title_config").into_owned(),
			"settings",
			"overlays_picker.noun_config",
		);
		picker.verb = "overlays_picker.verb_change";
		picker.rows = config_rows(options, level);
		picker.selected = picker.rows.first().map(|r| r.id.clone());
		picker
	}

	/// The stored sessions, filled by [`Feed::Sessions`]; `current` is the
	/// open one.
	pub fn sessions(current: Option<&str>) -> Self {
		let mut picker = Self::new(
			SESSIONS,
			stencil_i18n::tr!("overlays_picker.title_sessions").into_owned(),
			"history",
			"overlays_picker.noun_sessions",
		);
		picker.layout = "cards";
		picker.verb = "overlays_picker.verb_resume";
		picker.current = current.map(str::to_owned);
		picker.source = Source::Sessions { next: None, loading: true, start: false };
		picker
	}

	/// The sessions picker the chat opens on (`--sessions`): Esc starts a
	/// new session.
	pub fn startup() -> Self {
		let mut picker = Self::sessions(None);
		picker.source = Source::Sessions { next: None, loading: true, start: true };
		picker
	}

	/// The agents `launch` offers to switch to (omp first when found).
	pub fn agents(launch: &Launch) -> Self {
		let current = launch.agent.id.as_str();
		let mut picker = Self::new(
			"agents",
			stencil_i18n::tr!("overlays_picker.title_agents").into_owned(),
			"user",
			"overlays_picker.noun_agents",
		);
		picker.rows = launch
			.agents
			.iter()
			.map(|a| Row {
				id:     a.id.clone(),
				label:  a.name.clone(),
				detail: None,
				group:  None,
				facts:  Map::new(),
				title:  a.version.clone(),
				pick:   if a.id == current {
					Pick::Nothing
				} else {
					Pick::Agent(Target::Agent(a.id.clone()))
				},
			})
			.collect();
		if launch.omp {
			picker.rows.insert(0, Row {
				id:     "omp".into(),
				label:  "omp".into(),
				detail: Some(stencil_i18n::tr!("overlays_picker.oh_my_pi_s_own_chat").into_owned()),
				group:  None,
				facts:  Map::new(),
				title:  None,
				pick:   Pick::Agent(Target::Omp),
			});
		}
		picker.mark_current(current.to_owned());
		picker
	}

	/// The prompts sent before (`history`, oldest first), newest first and
	/// each once; picking one puts it in the composer.
	pub fn prompts(history: &[String]) -> Self {
		let mut picker = Self::new(
			"prompts",
			stencil_i18n::tr!("overlays_picker.title_prompts").into_owned(),
			"history",
			"overlays_picker.noun_prompts",
		);
		picker.verb = "overlays_picker.verb_edit";
		let mut seen = stencil_hash::HashSet::default();
		picker.rows = history
			.iter()
			.rev()
			.filter(|text| seen.insert(text.as_str()))
			.enumerate()
			.map(|(i, text)| Row {
				id:     i.to_string(),
				label:  text.split_whitespace().collect::<Vec<_>>().join(" "),
				detail: None,
				group:  None,
				facts:  Map::new(),
				title:  None,
				pick:   Pick::Prompt(text.clone()),
			})
			.collect();
		picker.selected = picker.rows.first().map(|r| r.id.clone());
		picker
	}

	/// The action bar: the primary verb, Delete, the scope flip and Close;
	/// none on the model switcher (Enter picks, Esc or the backdrop closes).
	fn actions(&self) -> Vec<Value> {
		if self.switcher {
			return Vec::new();
		}
		let mut actions = vec![
			json!({"id": "use", "keys": ["enter"], "label": stencil_i18n::tr!(self.verb), "primary": true}),
		];
		if self.delete_note.is_some() {
			actions.push(json!({"id": "delete", "keys": ["backspace"], "label": stencil_i18n::tr!("overlays_picker.delete").into_owned()}));
		}
		if let Some(scope) = self.scope {
			let label = match scope.other() {
				Scope::All => stencil_i18n::tr!("overlays_picker.all_folders").into_owned(),
				Scope::Here => stencil_i18n::tr!("overlays_picker.this_folder").into_owned(),
			};
			actions.push(json!({"id": "scope", "keys": ["tab"], "label": label}));
		}
		actions.push(json!({"end": true, "id": "close", "keys": ["esc"], "label": stencil_i18n::tr!("overlays_picker.close").into_owned()}));
		actions
	}

	/// Marks row `id` current and highlights it.
	fn mark_current(&mut self, id: String) {
		self.selected = Some(id.clone());
		self.current = Some(id);
	}

	/// The ids shown, in order, and the `order` prop (groups and ids).
	fn shown(&self) -> (Vec<String>, Vec<Value>, Map<String, Value>) {
		let haystacks = self
			.rows
			.iter()
			.map(|r| (r, format!("{} {}", r.label, r.detail.as_deref().unwrap_or_default())));
		let ranked =
			stencil_textbuf::fuzzy::rank(haystacks, &self.query, |(_, text): &(&Row, String)| {
				text.as_str()
			});
		let mut ids = Vec::new();
		let mut order = Vec::new();
		let mut hits = Map::new();
		let mut groups: Vec<(String, Vec<String>)> = Vec::new();
		for hit in &ranked {
			let row = hit.item.0;
			let group = match (&self.source, &row.group) {
				(Source::Sessions { .. }, _) if !self.query.is_empty() => {
					Some(stencil_i18n::tr!("overlays_picker.matches").into_owned())
				},
				(_, group) => group.clone(),
			};
			if !hit.hits.is_empty() {
				hits.insert(row.id.clone(), json!(search::hit_runs(&row.label, &hit.hits)));
			}
			if let Some(g) = group {
				match groups.iter_mut().find(|(name, _)| *name == g) {
					Some((_, list)) => list.push(row.id.clone()),
					None => groups.push((g, vec![row.id.clone()])),
				}
			} else {
				ids.push(row.id.clone());
				order.push(Value::String(row.id.clone()));
			}
		}
		for (group, list) in groups {
			order.push(json!({"group": group, "label": group, "count": list.len()}));
			for id in list {
				order.push(Value::String(id.clone()));
				ids.push(id);
			}
		}
		(ids, order, hits)
	}

	/// The highlighted row, kept among the shown ones.
	fn selection(&self, shown: &[String]) -> Option<String> {
		self
			.selected
			.clone()
			.filter(|s| shown.contains(s))
			.or_else(|| shown.first().cloned())
	}

	/// The model the thinking slider is for: the highlighted one, else (no
	/// match for the search) the session's.
	fn slider_model<'a>(&'a self, selected: Option<&'a str>) -> Option<&'a str> {
		selected.or(self.current.as_deref())
	}

	/// Moves the thinking slider as `to` says, given the model it is for.
	fn move_level(&mut self, to: impl FnOnce(&mut Level, &str)) {
		let (shown, ..) = self.shown();
		let selected = self.selection(&shown);
		let model = self.slider_model(selected.as_deref()).map(str::to_owned);
		if let Some((level, model)) = self.level.as_mut().zip(model) {
			to(level, &model);
		}
	}

	/// Picks row `id`.
	fn pick(&mut self, id: Option<&str>) -> Step {
		let id = id.filter(|id| self.deleting.as_deref() != Some(*id));
		let Some(row) = id.and_then(|id| self.rows.iter_mut().find(|r| r.id == id)) else {
			return Step::Stay;
		};
		match row.pick.clone() {
			Pick::Value(config, value) => Step::Finish(Effect::SetConfig {
				id:    config,
				value: acp::SessionConfigOptionValue::value_id(value),
			}),
			Pick::Flip(config, on) => {
				row.pick = Pick::Flip(config.clone(), !on);
				row.facts.insert("value".into(), Value::String(toggle(!on)));
				Step::Run(Effect::SetConfig {
					id:    config,
					value: acp::SessionConfigOptionValue::boolean(!on),
				})
			},
			Pick::Values(option) => match Self::values(&option) {
				Some(values) => Step::Run(Effect::Open(Box::new(values))),
				None => Step::Stay,
			},
			Pick::Models(switcher) => {
				let (option, level) = *switcher;
				match Self::models(&option, level) {
					Some(models) => Step::Run(Effect::Open(Box::new(models))),
					None => Step::Stay,
				}
			},
			Pick::Mode(mode) => Step::Finish(Effect::SetMode(mode)),
			Pick::Model(model) => Step::Finish(Effect::SwitchModel {
				model,
				effort: self
					.level
					.as_ref()
					.and_then(|level| level.moved(&row.id))
					.cloned(),
			}),
			Pick::Session { id, .. } if self.current.as_deref() == Some(&*id.0) => Step::Close,
			Pick::Session { id, cwd, add_dirs } => Step::Finish(Effect::Load { id, cwd, add_dirs }),
			Pick::Agent(target) => Step::Finish(Effect::Switch(target)),
			Pick::Prompt(text) => Step::Finish(Effect::Draft(text)),
			Pick::Rewind(entry) => Step::Finish(Effect::Rewind(entry)),
			Pick::Nothing => self.keep_level(),
		}
	}

	/// Closes, setting the thought level the slider moved to: the current
	/// model's, so nothing waits for a switch.
	fn keep_level(&self) -> Step {
		match self
			.level
			.as_ref()
			.zip(self.current.as_deref())
			.and_then(|(level, model)| level.kept(model))
		{
			Some((id, value)) => Step::Finish(Effect::SetConfig {
				id,
				value: acp::SessionConfigOptionValue::value_id(value),
			}),
			None => Step::Close,
		}
	}

	/// Esc: closes, or at startup starts a new session; on the current model
	/// the switcher keeps the level its slider moved to (as omp's does).
	fn dismiss(&self) -> Step {
		match self.source {
			Source::Sessions { start: true, .. } => Step::Finish(Effect::NewSession),
			_ if self.selected == self.current => self.keep_level(),
			_ => Step::Close,
		}
	}

	/// The next page when the selection reached the last loaded row.
	fn more(&mut self, shown: &[String]) -> Step {
		if let Source::Sessions { next: Some(cursor), loading, .. } = &mut self.source
			&& !*loading
			&& self.selected.is_some()
			&& shown.last() == self.selected.as_ref()
		{
			*loading = true;
			return Step::Run(Effect::MoreSessions(cursor.clone()));
		}
		Step::Stay
	}
}

/// The rows of `/config` for `options`, with the model row's thinking slider
/// `level`.
fn config_rows(options: &[acp::SessionConfigOption], level: Option<&Level>) -> Vec<Row> {
	options
		.iter()
		.map(|o| {
			let (value, pick) = match &o.kind {
				acp::SessionConfigKind::Select(s) => {
					let pick = if o.category == Some(acp::SessionConfigOptionCategory::Model) {
						Pick::Models(Box::new((o.clone(), level.cloned())))
					} else {
						Pick::Values(Box::new(o.clone()))
					};
					(current_name(s).unwrap_or_default().to_owned(), pick)
				},
				acp::SessionConfigKind::Boolean(b) => {
					(toggle(b.current_value), Pick::Flip(o.id.clone(), b.current_value))
				},
				_ => (String::new(), Pick::Nothing),
			};
			let mut facts = Map::new();
			facts.insert("value".into(), Value::String(value));
			Row {
				id: o.id.0.to_string(),
				label: o.name.clone(),
				detail: o.description.clone(),
				group: None,
				facts,
				title: None,
				pick,
			}
		})
		.collect()
}

/// The row of a stored session; `folder` is the folder it shows (another
/// folder's session while every folder is listed).
fn session_row(info: acp::SessionInfo, folder: Option<String>, now: jiff::Timestamp) -> Row {
	let at = info
		.updated_at
		.as_deref()
		.and_then(|s| s.parse::<jiff::Timestamp>().ok());
	let mut facts = Map::new();
	facts.insert(
		"when".into(),
		Value::String(at.map_or_default(|at| {
			stencil_time::ago(now.as_second(), at.as_second(), stencil_time::Format {
				rounding: stencil_time::Rounding::Nearest,
				..stencil_time::Format::COMPACT
			})
		})),
	);
	let label = info
		.title
		.clone()
		.filter(|t| !t.trim().is_empty())
		.unwrap_or_else(|| stencil_i18n::tr!("overlays_picker.untitled_session").into_owned());
	let cwd = (!info.cwd.is_empty()).then_some(info.cwd);
	Row {
		id: info.session_id.0.to_string(),
		label,
		detail: folder,
		group: Some(
			at.map_or_else(|| stencil_i18n::tr!("overlays_picker.day_earlier"), |at| day(at, now))
				.into_owned(),
		),
		facts,
		title: at.map(|at| at.strftime("%Y-%m-%d %H:%M").to_string()),
		pick: Pick::Session { id: info.session_id, cwd, add_dirs: info.additional_directories },
	}
}

/// The folder a session row shows: `cwd` home relative (`~/…`), or `None`
/// when it is the chat's folder `chat` (or unknown). `chat` is
/// [`canonical`]; `cwd` is compared canonicalized, so paths differing only
/// by symlinks (`/tmp/x`, `/private/tmp/x`) are the same folder.
fn folder_label(cwd: &Path, chat: Option<&Path>, home: Option<&Path>) -> Option<String> {
	if cwd.is_empty() || chat.is_some_and(|chat| *canonical(cwd) == *chat) {
		return None;
	}
	if let Some(rel) = home.and_then(|home| cwd.strip_prefix(home).ok()) {
		return Some(if rel.is_empty() {
			"~".to_owned()
		} else {
			format!("~/{}", rel.display())
		});
	}
	Some(cwd.display().to_string())
}

/// `path` with symlinks resolved, or as given when that fails (gone, or not
/// on this machine).
fn canonical(path: &Path) -> std::borrow::Cow<'_, Path> {
	std::fs::canonicalize(path).map_or(std::borrow::Cow::Borrowed(path), std::borrow::Cow::Owned)
}

/// The displayed state of a boolean setting.
fn toggle(on: bool) -> String {
	if on {
		stencil_i18n::tr!("overlays_picker.on").into_owned()
	} else {
		stencil_i18n::tr!("overlays_picker.off").into_owned()
	}
}

/// Today / Yesterday / This week / Earlier, by local calendar day.
fn day(at: jiff::Timestamp, now: jiff::Timestamp) -> std::borrow::Cow<'static, str> {
	let zone = jiff::tz::TimeZone::system();
	let today = now.to_zoned(zone.clone()).date();
	let then = at.to_zoned(zone).date();
	let days = (today - then).get_days();
	match days {
		..=0 => stencil_i18n::tr!("overlays_picker.day_today"),
		1 => stencil_i18n::tr!("overlays_picker.day_yesterday"),
		2..=6 => stencil_i18n::tr!("overlays_picker.day_this_week"),
		_ => stencil_i18n::tr!("overlays_picker.day_earlier"),
	}
}

impl Overlay for Picker {
	fn key(&self) -> &str {
		&self.key
	}

	fn node(&self, _id: &str) -> Node<Msg> {
		let (shown, order, hits) = self.shown();
		let selected = self.selection(&shown);
		let items: Vec<Value> = self
			.rows
			.iter()
			.map(|r| {
				let mut item = json!({"id": r.id, "label": r.label});
				if let Some(detail) = &r.detail {
					item["detail"] = json!(detail);
				}
				if !r.facts.is_empty() {
					item["facts"] = Value::Object(r.facts.clone());
				}
				if let Some(title) = &r.title {
					item["title"] = json!(title);
				}
				if self.deleting.as_ref() == Some(&r.id) {
					item["detail"] = json!(stencil_i18n::tr!("overlays_picker.deleting").into_owned());
					item["badges"] = json!([{"text": stencil_i18n::tr!("overlays_picker.deleting").into_owned(), "tone": "warning"}]);
					item["disabled"] = json!(stencil_i18n::tr!("overlays_picker.deleting").into_owned());
				}
				item
			})
			.collect();
		let loading = matches!(self.source, Source::Sessions { loading: true, .. });
		let state = if self.error.is_some() {
			"error"
		} else if loading && self.rows.is_empty() {
			"loading"
		} else {
			"ready"
		};
		let columns = if self.source == Source::Fixed {
			if self.rows.iter().any(|r| r.facts.contains_key("value")) {
				json!([{"format": "dim", "id": "value"}])
			} else {
				json!([])
			}
		} else {
			json!([{"format": "time", "id": "when"}])
		};
		let actions = self.actions();
		let key = self.key.clone();
		let on = move |action: Action| Msg::Overlay(key.clone(), action);
		let (select, activate) = (on.clone(), on.clone());
		let mut picker = ui::picker()
			.key(self.key.as_str())
			.prop("icon", self.icon)
			.prop("noun", self.noun.as_str())
			.prop("placeholder", &self.placeholder)
			.prop("layout", self.layout)
			.prop("state", state)
			.prop("items", items)
			.prop("order", order)
			.prop("hits", hits)
			.prop("columns", columns)
			.prop("query", &self.query)
			.prop("current", self.current.iter().collect::<Vec<_>>())
			.prop(
				"empty",
				if self.scope == Some(Scope::Here) {
					stencil_i18n::tr!("overlays_picker.empty_folder", noun = self.noun.as_str())
				} else {
					stencil_i18n::tr!("overlays_picker.empty", noun = self.noun.as_str())
				},
			)
			.prop("total", self.rows.len())
			.prop("actions", Value::Array(actions))
			.on_select(move |item| select(Action::Select(item.to_owned())))
			.on_activate(move |item| activate(Action::Activate(item.to_owned())));
		for act in ["use", "close", "clear", "retry", "delete", "delete-confirm", "cancel", "scope"] {
			let on = on.clone();
			picker = picker.on_action_with(act, move |a| on(Action::Act(a.act.clone())));
		}
		picker = if self.switcher {
			picker
				.prop("size", "md")
				.prop("anchor", "composer")
				.prop("search", "list")
				.prop("density", "snug")
		} else {
			picker.prop("title", &self.title).prop("size", "lg")
		};
		if let Some(level) = &self.level {
			let shown = self
				.slider_model(selected.as_deref())
				.and_then(|model| level.prop(model));
			picker = match shown {
				Some(level) => picker
					.prop("level", level)
					.on_action_with("level", move |a| {
						let step = a.value.as_ref().and_then(Value::as_str).unwrap_or_default();
						on(Action::Level(step.to_owned()))
					}),
				// No slider for a model without levels, but the prop stays: a
				// phone draws omp's own thinking stops, which do nothing here,
				// in a models sheet without one.
				None => picker.prop("level", json!({"steps": []})),
			};
		}
		if let Some(selected) = selected {
			picker = picker.prop("selected", selected);
		}
		if let Some(error) = &self.error {
			picker = picker.prop("message", error);
		}
		if let Some(notice) = &self.notice {
			picker = picker.prop("subtitle", notice);
		}
		let confirm = self
			.confirm
			.as_ref()
			.and_then(|id| self.rows.iter().find(|r| r.id == *id));
		picker = picker.prop(
			"confirm",
			confirm.map_or(Value::Null, |row| {
				let note = self.delete_note.as_deref().unwrap_or_default();
				let text = stencil_i18n::tr!(
					"overlays_picker.confirm_delete",
					label = row.label.as_str(),
					note = note
				);
				json!({
					"text": text.trim_end(),
					"act": "delete-confirm",
					"label": stencil_i18n::tr!("overlays_picker.delete").into_owned(),
				})
			}),
		);
		picker.into()
	}

	fn key_press(&mut self, key: &Key) -> Step {
		let (shown, ..) = self.shown();
		self.selected = self.selection(&shown);
		self.notice = None;
		if self.confirm.is_some() {
			if key.is("enter") || key.is("y") {
				return self.delete();
			}
			if key.is("escape") || key.is("n") {
				self.confirm = None;
			}
			return Step::Stay;
		}
		if (key.is("backspace") || key.is("delete"))
			&& self.query.is_empty()
			&& self.delete_note.is_some()
		{
			return self.ask_delete();
		}
		if key.is("escape") {
			return self.dismiss();
		}
		if key.is("enter") {
			let selected = self.selected.clone();
			return self.pick(selected.as_deref());
		}
		if key.is("tab") && self.scope.is_some() {
			return self.flip_scope();
		}
		// ←/→ step the thinking slider: the search has no caret to move.
		if self.level.is_some() && (key.is("left") || key.is("right")) {
			let delta = if key.is("left") { -1 } else { 1 };
			self.move_level(|level, model| level.step(model, delta));
			return Step::Stay;
		}
		if let Some(to) = search::move_selection(key, &shown, self.selected.as_deref()) {
			self.selected = Some(to);
			return self.more(&shown);
		}
		if let Some(query) = search::edit_query(key, &self.query) {
			self.query = query;
		}
		Step::Stay
	}

	fn action(&mut self, action: Action) -> Step {
		match action {
			Action::Select(item) => {
				self.selected = Some(item);
				let (shown, ..) = self.shown();
				self.more(&shown)
			},
			Action::Activate(item) => self.pick(Some(&item)),
			Action::Act(act) => match act.as_str() {
				"use" => {
					let selected = self.selected.clone();
					self.pick(selected.as_deref())
				},
				"close" => self.dismiss(),
				"delete" => self.ask_delete(),
				"delete-confirm" => self.delete(),
				"cancel" => {
					self.confirm = None;
					Step::Stay
				},
				"scope" => self.flip_scope(),
				"clear" => {
					self.query.clear();
					Step::Stay
				},
				"retry" => match &mut self.source {
					Source::Sessions { loading, .. } => {
						*loading = true;
						self.error = None;
						Step::Run(Effect::MoreSessions(String::new()))
					},
					Source::Fixed => Step::Stay,
				},
				_ => Step::Stay,
			},
			Action::Level(step) => {
				self.move_level(|level, model| level.set(model, &step));
				Step::Stay
			},
			Action::Edit(_) | Action::Undo | Action::Focus(_) => Step::Stay,
		}
	}

	fn feed(&mut self, feed: Feed) {
		match feed {
			Feed::Sessions { list, next: cursor } => {
				let now = jiff::Timestamp::now();
				let home = stencil_os::user::home();
				let mut list = list;
				// Newest first; ACP doesn't promise an order.
				list.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
				let all = self.scope == Some(Scope::All);
				let chat = self.folder.as_deref().filter(|_| all).map(canonical);
				for info in list {
					let folder = if all {
						folder_label(&info.cwd, chat.as_deref(), home.as_deref())
					} else {
						None
					};
					let row = session_row(info, folder, now);
					if !self.rows.iter().any(|r| r.id == row.id) {
						self.rows.push(row);
					}
				}
				if let Source::Sessions { next, loading, .. } = &mut self.source {
					*next = cursor.filter(|c| !c.is_empty());
					*loading = false;
				}
				if self.selected.is_none() {
					self.selected = self
						.rows
						.iter()
						.find(|r| Some(&r.id) != self.current.as_ref())
						.or_else(|| self.rows.first())
						.map(|r| r.id.clone());
				}
			},
			Feed::Failed(err) => {
				self.deleting = None;
				if let Source::Sessions { loading, .. } = &mut self.source {
					*loading = false;
				}
				self.error = Some(err);
			},
			Feed::Deleted(session) => {
				let id = session.0.to_string();
				if self.deleting.as_ref() == Some(&id) {
					self.deleting = None;
				}
				let Some(at) = self.rows.iter().position(|r| r.id == id) else {
					return;
				};
				self.rows.remove(at);
				if self.confirm.as_ref() == Some(&id) {
					self.confirm = None;
				}
				if self.selected.as_ref() == Some(&id) {
					self.selected = self
						.rows
						.get(at)
						.or_else(|| self.rows.last())
						.map(|r| r.id.clone());
				}
			},
			Feed::Config { options, level } if self.key == CONFIG => {
				self.rows = config_rows(&options, level.as_ref());
				if self
					.selected
					.as_ref()
					.is_none_or(|id| !self.rows.iter().any(|r| r.id == *id))
				{
					self.selected = self.rows.first().map(|r| r.id.clone());
				}
			},
			Feed::Config { .. } | Feed::Agents(_) | Feed::TrafficAppend(_) => {},
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A deletable sessions picker on `s1` fed `s1` and `s2`.
	fn sessions() -> Picker {
		let mut picker = Picker::sessions(Some("s1")).deletable("This removes the session.");
		let list = ["s1", "s2"]
			.iter()
			.map(|id| {
				serde_json::from_value(json!({"sessionId": id, "cwd": "/tmp", "title": id}))
					.expect("a valid session")
			})
			.collect();
		picker.feed(Feed::Sessions { list, next: None });
		picker
	}

	/// What `picker` gives the composer for `key`.
	fn drafted(picker: &mut Picker, key: &str) -> Option<String> {
		match picker.key_press(&Key::named(key)) {
			Step::Finish(Effect::Draft(text)) => Some(text),
			_ => None,
		}
	}

	#[test]
	fn ctrl_r_lists_each_prompt_once_newest_first_and_drafts_it_whole() {
		let history = ["fix the test", "two\nlines", "fix the test", "explain"].map(String::from);
		let mut picker = Picker::prompts(&history);
		let labels: Vec<_> = picker.rows.iter().map(|r| r.label.as_str()).collect();
		assert_eq!(labels, ["explain", "fix the test", "two lines"]);
		assert_eq!(drafted(&mut picker, "enter").as_deref(), Some("explain"));
		// Typing searches; the pick keeps the prompt's own newlines.
		let mut picker = Picker::prompts(&history);
		for c in ["l", "i", "n", "e", "s"] {
			picker.key_press(&Key { text: Some(c.into()), ..Key::named(c) });
		}
		assert_eq!(drafted(&mut picker, "enter").as_deref(), Some("two\nlines"));
		assert!(Picker::prompts(&[]).rows.is_empty());
	}

	#[test]
	fn backspace_confirms_then_deletes_and_the_feed_removes_the_row() {
		let mut picker = sessions();
		assert!(matches!(picker.key_press(&Key::named("backspace")), Step::Stay));
		assert_eq!(picker.confirm.as_deref(), Some("s2"));
		assert!(matches!(picker.key_press(&Key::named("n")), Step::Stay));
		assert_eq!(picker.confirm, None);
		picker.key_press(&Key::named("backspace"));
		match picker.key_press(&Key::named("y")) {
			Step::Run(Effect::DeleteSession(id)) => assert_eq!(&*id.0, "s2"),
			_ => panic!("y confirms the delete"),
		}
		picker.feed(Feed::Deleted(acp::SessionId::new("s2")));
		assert_eq!(
			picker
				.rows
				.iter()
				.map(|r| r.id.as_str())
				.collect::<Vec<_>>(),
			["s1"]
		);
		assert_eq!(picker.selected.as_deref(), Some("s1"));
	}

	#[test]
	fn the_delete_key_asks_like_backspace() {
		let mut picker = sessions();
		assert!(matches!(picker.key_press(&Key::named("delete")), Step::Stay));
		assert_eq!(picker.confirm.as_deref(), Some("s2"));
	}

	#[test]
	fn a_row_being_deleted_cannot_be_opened_or_deleted_again() {
		let mut picker = sessions();
		picker.key_press(&Key::named("backspace"));
		assert!(matches!(picker.key_press(&Key::named("y")), Step::Run(Effect::DeleteSession(_))));
		assert_eq!(picker.selected.as_deref(), Some("s2"));
		assert!(matches!(picker.key_press(&Key::named("enter")), Step::Stay));
		assert!(matches!(picker.action(Action::Activate("s2".into())), Step::Stay));
		assert!(matches!(picker.action(Action::Act("use".into())), Step::Stay));
		picker.key_press(&Key::named("backspace"));
		assert_eq!(picker.confirm, None, "no second delete while one is pending");
		picker.feed(Feed::Failed("denied".into()));
		assert_eq!(picker.deleting, None, "a failure lifts the guard");
		picker.feed(Feed::Deleted(acp::SessionId::new("s2")));
		assert!(picker.rows.iter().all(|r| r.id != "s2"));
	}

	#[test]
	fn a_legacy_model_is_picked_through_set_model() {
		let models = legacy::Models {
			current:   "gemini-2.5-pro".into(),
			available: vec![
				legacy::Model {
					id:          "gemini-2.5-pro".into(),
					name:        "Gemini 2.5 Pro".into(),
					description: None,
				},
				legacy::Model {
					id:          "gemini-2.5-flash".into(),
					name:        "Gemini 2.5 Flash".into(),
					description: Some("Fast".into()),
				},
			],
		};
		let mut picker = Picker::legacy_models(&models, None);
		assert_eq!(picker.current.as_deref(), Some("gemini-2.5-pro"));
		assert_eq!(picker.selected.as_deref(), Some("gemini-2.5-pro"));
		assert!(
			matches!(picker.key_press(&Key::named("enter")), Step::Close),
			"the current model closes"
		);
		let mut picker = Picker::legacy_models(&models, None);
		picker.key_press(&Key::named("down"));
		match picker.key_press(&Key::named("enter")) {
			Step::Finish(Effect::SwitchModel { model: ModelChoice::Legacy(id), effort: None }) => {
				assert_eq!(id, "gemini-2.5-flash");
			},
			_ => panic!("Enter sets the highlighted model"),
		}
	}

	/// A model option (Sonnet, Opus current) and a thought level option (Low,
	/// Medium current, High).
	fn model_config() -> Vec<acp::SessionConfigOption> {
		serde_json::from_value(json!([
			{"id": "model", "name": "Model", "category": "model", "type": "select",
				"currentValue": "opus", "options": [{"value": "sonnet", "name": "Sonnet"}, {"value": "opus", "name": "Opus"}]},
			{"id": "effort", "name": "Thinking", "category": "thought_level", "type": "select",
				"currentValue": "medium", "options": [{"value": "low", "name": "Low"}, {"value": "medium", "name": "Medium"}, {"value": "high", "name": "High"}]},
		]))
		.expect("config")
	}

	/// The model switcher over [`model_config`], after `keys`; then what the
	/// last key did.
	fn switcher_after(keys: &[&str]) -> Step {
		let config = model_config();
		let mut picker = Picker::models(&config[0], Level::of(&config[1])).expect("a select option");
		let (&last, before) = keys.split_last().expect("a key");
		for &key in before {
			picker.key_press(&Key::named(key));
		}
		picker.key_press(&Key::named(last))
	}

	/// The model and the level after it that `step` switches to.
	fn switched(step: Step) -> Option<(String, Option<String>)> {
		match step {
			Step::Finish(Effect::SwitchModel { model: ModelChoice::Config(id, value), effort }) => {
				assert_eq!(&*id.0, "model");
				Some((value.0.to_string(), effort.map(|e| e.0.to_string())))
			},
			_ => None,
		}
	}

	/// The thought level `step` sets alone.
	fn level_set(step: Step) -> Option<String> {
		match step {
			Step::Finish(Effect::SetConfig {
				id,
				value: acp::SessionConfigOptionValue::ValueId { value },
			}) if &*id.0 == "effort" => Some(value.0.to_string()),
			_ => None,
		}
	}

	#[test]
	fn a_level_moved_on_the_slider_follows_the_picked_model() {
		let pick = |keys: &[&str]| switched(switcher_after(keys));
		assert_eq!(pick(&["up", "enter"]), Some(("sonnet".into(), None)));
		assert_eq!(pick(&["right", "up", "enter"]), Some(("sonnet".into(), Some("high".into()))));
		// The ends hold; back on the session's level, nothing follows.
		assert_eq!(
			pick(&["right", "right", "right", "up", "enter"]),
			Some(("sonnet".into(), Some("high".into())))
		);
		assert_eq!(
			pick(&["left", "left", "up", "enter"]),
			Some(("sonnet".into(), Some("low".into())))
		);
		assert_eq!(pick(&["right", "left", "up", "enter"]), Some(("sonnet".into(), None)));
	}

	#[test]
	fn on_the_current_model_a_moved_level_is_set_alone_by_enter_or_esc() {
		assert!(matches!(switcher_after(&["enter"]), Step::Close));
		assert!(matches!(switcher_after(&["escape"]), Step::Close));
		assert_eq!(level_set(switcher_after(&["left", "enter"])).as_deref(), Some("low"));
		assert_eq!(level_set(switcher_after(&["right", "escape"])).as_deref(), Some("high"));
		// Esc elsewhere drops it.
		assert!(matches!(switcher_after(&["right", "up", "escape"]), Step::Close));
	}

	#[test]
	fn the_sliders_release_moves_it_and_config_opens_the_switcher_with_it() {
		let config = model_config();
		let mut picker = Picker::models(&config[0], Level::of(&config[1])).expect("a select option");
		picker.action(Action::Level("nope".into()));
		picker.action(Action::Level("high".into()));
		assert_eq!(level_set(picker.key_press(&Key::named("enter"))).as_deref(), Some("high"));
		// `/config` → Model: the same switcher, slider included.
		let mut config = Picker::config(&config, Level::of(&config[1]).as_ref());
		let Step::Run(Effect::Open(mut models)) = config.key_press(&Key::named("enter")) else {
			panic!("the model row opens the switcher");
		};
		assert_eq!(models.key(), "models");
		models.key_press(&Key::named("left"));
		models.key_press(&Key::named("up"));
		assert_eq!(
			switched(models.key_press(&Key::named("enter"))),
			Some(("sonnet".into(), Some("low".into())))
		);
	}

	/// The label of the picker's scope action, if any.
	fn scope_label(picker: &Picker) -> Option<String> {
		picker
			.actions()
			.iter()
			.find(|a| a["id"] == "scope")
			.and_then(|a| a["label"].as_str().map(str::to_owned))
	}

	#[test]
	fn tab_flips_the_scope_and_rows_elsewhere_show_and_load_their_folder() {
		let mut picker = Picker::sessions(Some("here"))
			.scoped(Scope::Here)
			.in_folder("/work/a");
		assert_eq!(scope_label(&picker).as_deref(), Some("All folders"));
		picker.feed(Feed::Sessions {
			list: vec![acp::SessionInfo::new("here", "/work/a")],
			next: Some("c1".into()),
		});
		match picker.key_press(&Key::named("tab")) {
			Step::Run(Effect::SessionScope(Scope::All)) => {},
			_ => panic!("Tab asks for every folder's sessions"),
		}
		assert!(picker.rows.is_empty(), "the old scope's rows are dropped");
		assert!(matches!(picker.source, Source::Sessions { next: None, loading: true, .. }));
		assert_eq!(scope_label(&picker).as_deref(), Some("This folder"));
		let mut elsewhere: acp::SessionInfo =
			serde_json::from_value(json!({"sessionId": "there", "cwd": "/work/b", "title": "B"}))
				.expect("a valid session");
		elsewhere.additional_directories = vec![PathBuf::from("/work/shared")];
		picker.feed(Feed::Sessions {
			list: vec![acp::SessionInfo::new("here", "/work/a"), elsewhere],
			next: None,
		});
		let detail = |id: &str| {
			picker
				.rows
				.iter()
				.find(|r| r.id == id)
				.and_then(|r| r.detail.clone())
		};
		assert_eq!(detail("here"), None, "the chat's own folder isn't repeated");
		assert!(detail("there").is_some_and(|d| d.ends_with("work/b")));
		match picker.action(Action::Activate("there".into())) {
			Step::Finish(Effect::Load { id, cwd, add_dirs }) => {
				assert_eq!(&*id.0, "there");
				assert_eq!(cwd, Some(PathBuf::from("/work/b")));
				assert_eq!(add_dirs, [PathBuf::from("/work/shared")]);
			},
			_ => panic!("Enter loads the session in its folder"),
		}
		match picker.action(Action::Act("scope".into())) {
			Step::Run(Effect::SessionScope(Scope::Here)) => {},
			_ => panic!("the scope action flips back"),
		}
	}

	#[test]
	fn an_unscoped_picker_ignores_tab() {
		let mut picker = sessions();
		assert_eq!(scope_label(&picker), None);
		assert!(matches!(picker.key_press(&Key::named("tab")), Step::Stay));
		assert_eq!(picker.rows.len(), 2);
	}

	#[test]
	fn folders_read_home_relative() {
		let home = Path::new("/home/u");
		let chat = Some(Path::new("/home/u/a"));
		assert_eq!(folder_label(Path::new("/home/u/a"), chat, Some(home)), None);
		assert_eq!(
			folder_label(Path::new("/home/u/src/b"), chat, Some(home)).as_deref(),
			Some("~/src/b")
		);
		assert_eq!(folder_label(Path::new("/home/u"), chat, Some(home)).as_deref(), Some("~"));
		assert_eq!(folder_label(Path::new("/srv/c"), chat, Some(home)).as_deref(), Some("/srv/c"));
		assert_eq!(folder_label(Path::new(""), chat, Some(home)), None);
	}

	#[cfg(unix)]
	#[test]
	fn a_folder_reached_through_a_symlink_is_the_chat_s_own() {
		let dir = std::env::temp_dir().join(format!("tern-picker-{}", std::process::id()));
		let real = dir.join("real");
		std::fs::create_dir_all(&real).expect("a temp dir");
		let link = dir.join("link");
		let _ = std::fs::remove_file(&link);
		std::os::unix::fs::symlink(&real, &link).expect("a symlink");
		let chat = canonical(&real);
		assert_eq!(folder_label(&link, Some(&chat), None), None);
		assert_eq!(folder_label(&real, Some(&canonical(&link)), None), None);
		assert!(folder_label(&dir, Some(&chat), None).is_some());
		let _ = std::fs::remove_dir_all(&dir);
	}

	#[test]
	fn the_open_session_refuses_to_be_deleted() {
		let mut picker = sessions();
		picker.action(Action::Select("s1".into()));
		assert!(matches!(picker.key_press(&Key::named("backspace")), Step::Stay));
		assert_eq!(picker.confirm, None);
		assert!(picker.notice.is_some());
	}

	#[test]
	fn config_feed_refreshes_rows_sub_pickers_and_selection() {
		let config =
			|model: &str, effort: &str, fast: bool, mode: &str| -> Vec<acp::SessionConfigOption> {
				serde_json::from_value(json!([
					{"id": "model", "name": "Model", "category": "model", "type": "select",
						"currentValue": model, "options": [
							{"value": "sonnet", "name": "Sonnet"},
							{"value": "opus", "name": "Opus"}]},
					{"id": "effort", "name": "Reasoning effort", "category": "thought_level", "type": "select",
						"currentValue": effort, "options": [
							{"value": "low", "name": "Low"},
							{"value": "high", "name": "High"}]},
					{"id": "fast", "name": "Fast mode", "type": "boolean", "currentValue": fast},
					{"id": "mode", "name": "Mode", "category": "mode", "type": "select",
						"currentValue": mode, "options": [
							{"value": "auto", "name": "Auto review"},
							{"value": "full", "name": "Full access"}]},
				]))
				.expect("config")
			};
		let initial = config("opus", "high", false, "auto");
		let mut picker = Picker::config(&initial, Level::of(&initial[1]).as_ref());
		picker.action(Action::Select("mode".into()));
		picker.query = "m".into();

		let updated = config("sonnet", "low", true, "full");
		picker.feed(Feed::Config { options: updated.clone(), level: Level::of(&updated[1]) });
		assert_eq!(picker.selected.as_deref(), Some("mode"));
		assert_eq!(picker.query, "m");
		let value = |p: &Picker, id: &str| {
			p.rows
				.iter()
				.find(|r| r.id == id)
				.and_then(|r| r.facts.get("value"))
				.and_then(Value::as_str)
				.map(str::to_owned)
		};
		assert_eq!(value(&picker, "model").as_deref(), Some("Sonnet"));
		assert_eq!(value(&picker, "effort").as_deref(), Some("Low"));
		assert_eq!(value(&picker, "fast").as_deref(), Some("on"));
		assert_eq!(value(&picker, "mode").as_deref(), Some("Full access"));

		let Step::Run(Effect::Open(modes)) = picker.action(Action::Activate("mode".into())) else {
			panic!("activating mode opens its values picker");
		};
		let modes_node = modes.node("layer.modes");
		assert_eq!(modes_node.props().get("current"), Some(&json!(["full"])));
		assert_eq!(modes_node.props().get("selected"), Some(&json!("full")));

		let Step::Run(Effect::Open(models)) = picker.action(Action::Activate("model".into())) else {
			panic!("activating model opens the model switcher");
		};
		let models_node = models.node("layer.models");
		assert_eq!(models_node.props().get("current"), Some(&json!(["sonnet"])));
		assert_eq!(
			models_node
				.props()
				.get("level")
				.and_then(|l| l.get("value")),
			Some(&json!("low"))
		);

		// Dropping the selected row falls back to the first remaining row.
		picker.feed(Feed::Config { options: updated[..2].to_vec(), level: Level::of(&updated[1]) });
		assert_eq!(picker.selected.as_deref(), Some("model"));

		// Non-config pickers ignore Feed::Config.
		let mut other = Picker::values(&initial[3]).expect("a select option");
		other.feed(Feed::Config { options: updated, level: None });
		assert_eq!(other.current.as_deref(), Some("auto"));
		assert_eq!(other.rows.len(), 2);
	}
}
