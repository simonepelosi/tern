//! Converting a Lua workspace specification into the shared Rust tab builder.

use std::path::{Path, PathBuf};

use mlua::Table;

use super::layout::{dir, launch};
use crate::session::{Launch, TabSpec};

/// Converts the complete tree before any panes are created.
pub(super) fn spec(table: &Table) -> mlua::Result<TabSpec> {
	let first = table.get::<Option<Table>>(1)?;
	let second = table.get::<Option<Table>>(2)?;
	let cwd = table.get::<Option<String>>("cwd")?.map(PathBuf::from);
	let (sides, (leaf, focus)) = match (first, second) {
		(Some(a), Some(b)) => (Some(Box::new((spec(&a)?, spec(&b)?))), (Launch::default(), false)),
		(Some(a), None) => (None, leftmost(&a, cwd.as_deref())?),
		(None, _) => (None, leaf(table)?),
	};
	let split = if sides.is_some() {
		table
			.get::<Option<String>>("split")?
			.as_deref()
			.map(dir)
			.transpose()?
	} else {
		None
	};
	let ratio = if sides.is_some() {
		table.get::<Option<f32>>("ratio")?
	} else {
		None
	};
	if ratio.is_some_and(|r| !r.is_finite() || !(0.0..1.0).contains(&r) || r == 0.0) {
		return Err(mlua::Error::runtime(
			stencil_i18n::tr!("cli.plugins_cx_workspace.ratio_must_be_between_zero_and_one")
				.into_owned(),
		));
	}
	Ok(TabSpec { cwd, name: table.get("name")?, split, ratio, launch: leaf, focus, sides })
}

/// What a leaf runs, and whether it asks for the focus.
fn leaf(table: &Table) -> mlua::Result<(Launch, bool)> {
	let launch = launch(table.get::<Option<Table>>("launch")?.as_ref())?;
	Ok((launch, table.get::<Option<bool>>("focus")?.unwrap_or(false)))
}

// A partial tree retains the old builder's leftmost-leaf behavior.
fn leftmost(table: &Table, inherited: Option<&Path>) -> mlua::Result<(Launch, bool)> {
	let cwd = table.get::<Option<String>>("cwd")?.map(PathBuf::from);
	let cwd = cwd.as_deref().or(inherited);
	if let Some(first) = table.get::<Option<Table>>(1)? {
		return leftmost(&first, cwd);
	}
	let (mut launch, focus) = leaf(table)?;
	if launch.cwd.is_none() {
		launch.cwd = cwd.map(Path::to_path_buf);
	}
	Ok((launch, focus))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{layout::Dir, session::Session, settings::Settings};

	#[test]
	fn lua_and_rust_specs_build_the_same_tree() {
		let lua = mlua::Lua::new();
		let table = lua
			.load(
				"
			return {name='work', cwd='/tmp', split='down', ratio=0.3,
				{launch={command='one'}}, {split='right', {launch={command='two'}}, {}}}
		",
			)
			.eval::<Table>()
			.expect("Lua spec");
		let from_lua = spec(&table).expect("parsed spec");
		let rust = TabSpec {
			name: Some(String::from("work")),
			cwd: Some(PathBuf::from("/tmp")),
			split: Some(Dir::Down),
			ratio: Some(0.3),
			sides: Some(Box::new((
				TabSpec {
					launch: Launch { command: Some(String::from("one")), ..Launch::default() },
					..TabSpec::default()
				},
				TabSpec {
					split: Some(Dir::Right),
					sides: Some(Box::new((
						TabSpec {
							launch: Launch { command: Some(String::from("two")), ..Launch::default() },
							..TabSpec::default()
						},
						TabSpec::default(),
					))),
					..TabSpec::default()
				},
			))),
			..TabSpec::default()
		};
		assert_eq!(from_lua, rust);
		let mut a = Session::new(Settings::default(), PathBuf::from("/tmp"), true);
		let mut b = Session::new(Settings::default(), PathBuf::from("/tmp"), true);
		let (ta, missing) = a.build_tab(a.space, &from_lua);
		assert!(missing.is_empty());
		let (tb, missing) = b.build_tab(b.space, &rust);
		assert!(missing.is_empty());
		assert_eq!(a.tree(ta.expect("tab")), b.tree(tb.expect("tab")));
	}
}
