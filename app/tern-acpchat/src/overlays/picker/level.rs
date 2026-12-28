//! The model switcher's thinking slider: the levels of the highlighted
//! model, where the agent says which each has.

use serde_json::{Value, json};
use stencil_acp::{acp, ext::legacy};
use stencil_hash::HashMap;

use crate::config::choices;

/// The thinking levels agents name alike, low to high: orders a model's
/// levels and finds the nearest one for a model without the level asked for.
const LADDER: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Where the slider starts when the session's model has no level.
const START: &str = "high";

/// `level`'s place on the [`LADDER`].
fn rank(level: &str) -> Option<usize> {
	LADDER.iter().position(|&l| l == level)
}

/// A thinking level: its value and its name.
type Step = (acp::SessionConfigValueId, String);

/// The slider's levels and where it stands.
#[derive(Clone, Debug)]
pub struct Level {
	/// The session's thought level option, when it has one.
	option:  Option<acp::SessionConfigId>,
	/// Its name.
	label:   String,
	/// Its values, low to high as the agent lists them: the levels of every
	/// model not in `models`.
	steps:   Vec<Step>,
	/// The session's level.
	current: Option<acp::SessionConfigValueId>,
	/// The levels of the other models the agent tells them for, by model
	/// value; empty for one without any.
	models:  HashMap<String, Vec<Step>>,
	/// The level the slider was moved to, when not the session's.
	wanted:  Option<acp::SessionConfigValueId>,
}

impl Level {
	/// The slider over thought level option `option`'s values; `None` for
	/// fewer than two, or without the current one among them.
	pub fn of(option: &acp::SessionConfigOption) -> Option<Self> {
		let acp::SessionConfigKind::Select(select) = &option.kind else {
			return None;
		};
		let values = choices(select);
		(values.len() > 1 && values.iter().any(|v| v.value == select.current_value)).then(|| Self {
			option:  Some(option.id.clone()),
			label:   option.name.clone(),
			steps:   values
				.into_iter()
				.map(|v| (v.value.clone(), v.name.clone()))
				.collect(),
			current: Some(select.current_value.clone()),
			models:  HashMap::default(),
			wanted:  None,
		})
	}

	/// Antigravity's slider: [`Self::of`] the session's thought level option
	/// `effort`, which has the current model's levels only, and the other
	/// models' levels from `legacy`. That lists a model once per level
	/// (`gemini-4-neon-xhigh`, `Gemini Neon (XHigh)`), and one without levels
	/// once, as `models` does.
	pub fn antigravity(
		effort: Option<&acp::SessionConfigOption>,
		models: &acp::SessionConfigSelect,
		legacy: &legacy::Models,
	) -> Option<Self> {
		let mut level = effort.and_then(Self::of).unwrap_or_else(|| Self {
			option:  None,
			label:   stencil_i18n::tr!("overlays_picker.thinking_level").into_owned(),
			steps:   Vec::new(),
			current: None,
			models:  HashMap::default(),
			wanted:  None,
		});
		let values = choices(models);
		for listed in &legacy.available {
			if let Some(model) = values
				.iter()
				.find(|v| *v.value.0 == *listed.id || v.name.eq_ignore_ascii_case(&listed.name))
			{
				level.models.entry(model.value.0.to_string()).or_default();
				continue;
			}
			let Some((model, id)) = listed
				.id
				.rsplit_once('-')
				.filter(|(model, _)| values.iter().any(|v| *v.value.0 == **model))
			else {
				continue;
			};
			let known = level.steps.iter().find(|(value, _)| *value.0 == *id);
			let name = match known {
				Some((_, name)) => name.clone(),
				None if rank(id).is_some() => listed
					.name
					.strip_suffix(')')
					.and_then(|name| name.rsplit_once(" ("))
					.map_or(id, |(_, name)| name)
					.to_owned(),
				None => continue,
			};
			level
				.models
				.entry(model.to_owned())
				.or_default()
				.push((acp::SessionConfigValueId::new(id), name));
		}
		// The session's own option is the word on its model.
		level.models.remove(&*models.current_value.0);
		for steps in level.models.values_mut() {
			steps.sort_by_key(|(id, _)| rank(&id.0).unwrap_or(LADDER.len()));
		}
		(!level.steps.is_empty() || !level.models.is_empty()).then_some(level)
	}

	/// `model`'s levels.
	fn steps(&self, model: &str) -> &[Step] {
		self.models.get(model).unwrap_or(&self.steps)
	}

	/// The step the slider shows for `model`: the level it was moved to, else
	/// the session's, or the nearest one below that `model` has. `None` when
	/// `model` has no levels to choose from.
	fn shown(&self, model: &str) -> Option<usize> {
		let steps = self.steps(model);
		if steps.len() < 2 {
			return None;
		}
		let level = self
			.wanted
			.as_ref()
			.or(self.current.as_ref())
			.map_or(START, |id| &*id.0);
		if let Some(at) = steps.iter().position(|(id, _)| *id.0 == *level) {
			return Some(at);
		}
		let top = rank(level).or_else(|| rank(START));
		let below = steps
			.iter()
			.enumerate()
			.filter_map(|(at, (id, _))| Some((rank(&id.0)?, at)))
			.filter(|(rank, _)| Some(*rank) <= top)
			.max();
		Some(below.map_or(0, |(_, at)| at))
	}

	/// Moves the slider `delta` of `model`'s steps, stopping at either end.
	pub(super) fn step(&mut self, model: &str, delta: isize) {
		if let Some(at) = self.shown(model) {
			let steps = self.steps(model);
			let to = at.saturating_add_signed(delta).min(steps.len() - 1);
			if to != at {
				self.want(steps[to].0.clone());
			}
		}
	}

	/// Moves the slider to `model`'s level `id` (unknown ids leave it).
	pub(super) fn set(&mut self, model: &str, id: &str) {
		if let Some((id, _)) = self.steps(model).iter().find(|(v, _)| *v.0 == *id) {
			self.want(id.clone());
		}
	}

	/// Moves the slider to level `id`.
	fn want(&mut self, id: acp::SessionConfigValueId) {
		self.wanted = Some(id).filter(|id| self.current.as_ref() != Some(id));
	}

	/// The level to set with `model`: the one shown, unless the slider wasn't
	/// moved and shows the session's.
	pub(super) fn moved(&self, model: &str) -> Option<&acp::SessionConfigValueId> {
		let (id, _) = &self.steps(model)[self.shown(model)?];
		(self.wanted.is_some() || self.current.as_ref() != Some(id)).then_some(id)
	}

	/// The session's thought level option and the value to set it to, when the
	/// slider was moved on the session's model `model`.
	pub(super) fn kept(
		&self,
		model: &str,
	) -> Option<(acp::SessionConfigId, acp::SessionConfigValueId)> {
		Some((self.option.clone()?, self.moved(model)?.clone()))
	}

	/// The picker's `level` prop with `model` highlighted; `None` when it has
	/// no levels to choose from.
	pub(super) fn prop(&self, model: &str) -> Option<Value> {
		let at = self.shown(model)?;
		let steps = self.steps(model);
		let ids: Vec<Value> = steps
			.iter()
			.map(|(id, name)| json!({"id": &*id.0, "label": name}))
			.collect();
		Some(json!({
			"label": self.label,
			"icon": "brain",
			"keys": ["left", "right"],
			"steps": ids,
			"value": &*steps[at].0.0,
		}))
	}
}
