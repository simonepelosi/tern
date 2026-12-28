//! Files as Python on the demo computer sees them: below the home alone,
//! which reads `/Users/demo`.

use std::path::{Component, Path, PathBuf};

use super::{
	types::raise_with,
	value::{Exc, R, Sym, Value},
	vm::State,
};

/// How the home reads.
const HOME: &str = "/Users/demo";

/// `path` as programs on the demo computer name it.
pub(super) fn shown(state: &State, path: &Path) -> String {
	match path.strip_prefix(&state.home) {
		Ok(rest) if rest.as_os_str().is_empty() => String::from(HOME),
		Ok(rest) => format!("{HOME}/{}", rest.display()),
		Err(_) => path.display().to_string(),
	}
}

/// The real path of `name`; a missing file where it is outside the home.
pub(super) fn real(state: &State, name: &str) -> R<PathBuf> {
	let name = if name == "~" || name.starts_with("~/") {
		format!("{HOME}{}", &name[1..])
	} else {
		name.to_owned()
	};
	let path = match name.strip_prefix(HOME) {
		Some(rest) if rest.is_empty() || rest.starts_with('/') => {
			state.home.join(rest.trim_start_matches('/'))
		},
		_ => state.cwd.join(&name),
	};
	let mut clean = PathBuf::new();
	for part in path.components() {
		match part {
			Component::ParentDir => {
				clean.pop();
			},
			Component::CurDir => {},
			_ => clean.push(part),
		}
	}
	// A link out of the home leads nowhere either: the nearest folder that
	// exists says where the path really is.
	let there = clean
		.ancestors()
		.find_map(|dir| dir.canonicalize().ok())
		.unwrap_or_default();
	if clean.starts_with(&state.home) && there.starts_with(&state.home) {
		Ok(clean)
	} else {
		Err(raise_with("FileNotFoundError", vec![
			Value::Int(2),
			Value::from("No such file or directory"),
			Value::from(name),
		]))
	}
}

/// The exception for `error` on the file a program called `name`.
pub(super) fn failed(error: &std::io::Error, name: &str) -> Exc {
	use std::io::ErrorKind;
	let (kind, number, text) = match error.kind() {
		ErrorKind::NotFound => ("FileNotFoundError", 2, "No such file or directory"),
		ErrorKind::PermissionDenied => ("PermissionError", 13, "Permission denied"),
		ErrorKind::AlreadyExists => ("FileExistsError", 17, "File exists"),
		ErrorKind::NotADirectory => ("NotADirectoryError", 20, "Not a directory"),
		ErrorKind::IsADirectory => ("IsADirectoryError", 21, "Is a directory"),
		ErrorKind::DirectoryNotEmpty => ("OSError", 66, "Directory not empty"),
		_ => ("OSError", 5, "Input/output error"),
	};
	raise_with(kind, vec![Value::Int(number), Value::from(text), Value::from(name)])
}

/// The file module `name` is, along `sys.path`, with its text.
pub(super) fn module(state: &State, name: &str) -> Option<(PathBuf, String)> {
	let below = name.replace('.', "/");
	let sys = state.modules.get(&Sym::new("sys"));
	let listed = match sys {
		Some(Value::Module(sys)) => sys.names.borrow().get(&Sym::new("path")).cloned(),
		_ => None,
	};
	let dirs: Vec<PathBuf> = match listed {
		Some(Value::List(dirs)) => dirs
			.borrow()
			.iter()
			.filter_map(|dir| match dir {
				Value::Str(dir) => real(state, dir).ok(),
				_ => None,
			})
			.collect(),
		_ => vec![state.path.clone()],
	};
	dirs.iter().find_map(|dir| {
		["{}.py", "{}/__init__.py"].iter().find_map(|form| {
			let path = dir.join(form.replace("{}", &below));
			let text = std::fs::read_to_string(&path).ok()?;
			Some((path, text))
		})
	})
}
