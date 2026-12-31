//! Sessions and machines: Carly's `inspect` and `session` tools and
//! `cx.sessions` and `cx.hosts`.

use std::path::PathBuf;

use serde_json::{Value, json};

use crate::{
	session::hosts::{self, Host, HostKind, HostState},
	view::{Tern, read::Caps},
};

/// A bounded page in the direct tools' established format.
fn page(mut values: impl Iterator<Item = Value>, caps: &Caps) -> Value {
	let from = caps.from.unwrap_or(1).saturating_sub(1);
	let skipped = values.by_ref().take(from).count();
	let rows: Vec<_> = values.by_ref().take(caps.rows).collect();
	let more = values.count();
	let total = skipped + rows.len() + more;
	json!({ "rows": rows, "first": skipped + 1, "total": total, "more": more })
}

/// Session metadata independent of the visible tab, with native ids for direct
/// tools.
pub fn sessions(app: &Tern, caps: &Caps) -> Value {
	page(
		app.session.spaces.iter().map(|space| {
			json!({
				"id": space.id, "name": space.name,
				"color": space.color.map(crate::session::TabColor::key),
				"host": hosts::host_of(space.id),
				"current": space.id == app.session.space, "locked": space.locked,
				"note": space.note, "tabs": app.session.space_tabs(space.id).len(),
			})
		}),
		caps,
	)
}

/// A host's identity and connection metadata in the direct inspection format.
pub fn host_info(app: &Tern, host: &Host) -> Value {
	let (kind, address) = match &host.kind {
		HostKind::Local => ("local", None),
		HostKind::Remote(address) => ("remote", Some(address)),
	};
	let (state, detail) = match &host.link.state {
		HostState::Connecting => ("connecting", Value::Null),
		HostState::Resuming => ("resuming", Value::Null),
		HostState::Connected => ("connected", Value::Null),
		HostState::Stalled => ("stalled", Value::Null),
		HostState::Verify(fingerprint) => ("verify", json!({ "fingerprint": fingerprint })),
		HostState::Reconnecting { attempt, error } => {
			("reconnecting", json!({ "attempt": attempt, "error": error }))
		},
		HostState::Failed(error) => ("failed", json!({ "error": error })),
	};
	json!({ "id": host.id, "name": host.name, "kind": kind, "address": address,
		"state": state, "detail": detail, "identity": host.link.identity,
		"current": host.id == app.session.current_host() })
}

/// Hosts as the direct inspection tool has always returned them.
pub fn host_list(app: &Tern, caps: &Caps) -> Value {
	page(app.session.hosts().iter().map(|host| host_info(app, host)), caps)
}

/// Runs the shared direct session operation without changing its result format.
pub fn session(app: &mut Tern, args: &Value) -> Result<Value, String> {
	let operation = args
		.get("operation")
		.and_then(Value::as_str)
		.unwrap_or("list");
	let caps = Caps::default();
	if operation == "list" {
		return Ok(sessions(app, &caps));
	}
	let id = change_session(app, args, None)?;
	if operation == "create" {
		Ok(json!({ "created": id, "sessions": sessions(app, &caps) }))
	} else {
		Ok(json!({ "current_session": app.session.space, "sessions": sessions(app, &caps) }))
	}
}

/// Applies a shared lifecycle operation without constructing unused inspection
/// output.
pub fn change_session(app: &mut Tern, args: &Value, cwd: Option<PathBuf>) -> Result<u64, String> {
	let operation = args
		.get("operation")
		.and_then(Value::as_str)
		.unwrap_or("list");
	if operation == "create" {
		let name = args.get("name").and_then(Value::as_str).map(str::trim);
		if name.is_some_and(str::is_empty) {
			return Err(
				stencil_i18n::tr!("cli.plugins_ops_places.session_name_cannot_be_blank").into_owned(),
			);
		}
		let id = app.session.new_space_in(name.map(str::to_owned), cwd);
		return Ok(id);
	}
	let id = resolve_session(app, args.get("session"))?;
	match operation {
		"switch" => app.session.switch_space(id),
		"rename" => {
			let Some(name) = args
				.get("name")
				.and_then(Value::as_str)
				.map(str::trim)
				.filter(|name| !name.is_empty())
			else {
				return Err(
					stencil_i18n::tr!("cli.plugins_ops_places.rename_requires_a_nonblank_name")
						.into_owned(),
				);
			};
			app.session.rename_space(id, name.to_owned());
		},
		"close" => app.session.close_space(id),
		_ => {
			return Err(stencil_i18n::tr!(
				"cli.plugins_ops_places.unknown_session_operation",
				operation = stencil_i18n::Arg::display(&operation),
			));
		},
	}
	Ok(id)
}

/// Resolves a direct-tool session id or exact name; omission means current.
pub fn resolve_session(app: &Tern, value: Option<&Value>) -> Result<u64, String> {
	let Some(value) = value else {
		return Ok(app.session.space);
	};
	let found = value.as_u64().or_else(|| {
		value.as_str().and_then(|spec| {
			spec.parse::<u64>().ok().or_else(|| {
				app.session
					.spaces
					.iter()
					.find(|space| space.name == spec)
					.map(|space| space.id)
			})
		})
	});
	found
		.filter(|id| app.session.space_of(*id).is_some())
		.ok_or_else(|| {
			stencil_i18n::tr!(
				"cli.plugins_ops_places.unknown_session",
				value = stencil_i18n::Arg::display(&value),
			)
		})
}
