//! The session's config options (ACP `configOptions`): the select option of a
//! category (model, thought level, mode) and its values.

use stencil_acp::acp;

/// The values of a select option, groups flattened.
pub fn choices(select: &acp::SessionConfigSelect) -> Vec<&acp::SessionConfigSelectOption> {
	match &select.options {
		acp::SessionConfigSelectOptions::Ungrouped(list) => list.iter().collect(),
		acp::SessionConfigSelectOptions::Grouped(groups) => {
			groups.iter().flat_map(|g| &g.options).collect()
		},
		_ => Vec::new(),
	}
}

/// A select option's current value, with its name.
pub fn current(select: &acp::SessionConfigSelect) -> Option<&acp::SessionConfigSelectOption> {
	choices(select)
		.into_iter()
		.find(|o| o.value == select.current_value)
}

/// The name of a select option's current value.
pub fn current_name(select: &acp::SessionConfigSelect) -> Option<&str> {
	current(select).map(|o| o.name.as_str())
}

/// The model, thinking level and mode already have their own controls.
/// Make additional agent settings (e.g. Planner, Worker and Preset)
/// reachable from one button rather than crowding out the model name.
pub fn has_extra(options: &[acp::SessionConfigOption]) -> bool {
	use acp::SessionConfigOptionCategory::{Mode, Model, ThoughtLevel};
	options.iter().any(|o| match &o.kind {
		acp::SessionConfigKind::Select(_) => !matches!(o.category, Some(Model | ThoughtLevel | Mode)),
		acp::SessionConfigKind::Boolean(_) => true,
		_ => false,
	})
}

/// The select config option of `category`.
pub fn select_of<'a>(
	config: &'a [acp::SessionConfigOption],
	category: &acp::SessionConfigOptionCategory,
) -> Option<(&'a acp::SessionConfigOption, &'a acp::SessionConfigSelect)> {
	config.iter().find_map(|o| match &o.kind {
		acp::SessionConfigKind::Select(s) if o.category.as_ref() == Some(category) => Some((o, s)),
		_ => None,
	})
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::*;

	#[test]
	fn only_settings_without_their_own_control_need_the_settings_button() {
		let options = |extra: serde_json::Value| -> Vec<acp::SessionConfigOption> {
			let mut list = json!([
				{"id": "model", "name": "Model", "category": "model", "type": "select",
					"currentValue": "a", "options": [{"value": "a", "name": "A"}]},
				{"id": "effort", "name": "Effort", "category": "thought_level", "type": "select",
					"currentValue": "a", "options": [{"value": "a", "name": "A"}]},
			]);
			if !extra.is_null() {
				list.as_array_mut().expect("a list").push(extra);
			}
			serde_json::from_value(list).expect("options")
		};
		assert!(!has_extra(&options(serde_json::Value::Null)));
		assert!(has_extra(&options(
			json!({"id": "orchestrator_planner", "name": "Orchestrator Planner",
			"type": "select", "currentValue": "a", "options": [{"value": "a", "name": "A"}]})
		)));
	}
}
