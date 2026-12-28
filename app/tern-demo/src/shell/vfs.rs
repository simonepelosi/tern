//! The demo computer's file system as its programs see it ([`Vfs`]): the
//! home directory under the name [`HOME`], and nothing else.

use std::{
	fs, io,
	path::{Path, PathBuf},
};

/// What programs call the home directory; its real place is the app's own
/// storage, whose path means nothing to the user.
pub(super) const HOME: &str = "/Users/demo";

/// Maps the names programs use to real files, refusing any outside the home.
#[derive(Clone, Debug)]
pub(super) struct Vfs {
	/// The real home, canonical.
	home: PathBuf,
}

/// The error of a path that leads out of the home.
fn outside() -> io::Error {
	io::Error::new(io::ErrorKind::PermissionDenied, "Operation not permitted")
}

/// `text` below the directory `dir`: the rest of the path, or `None`.
fn below<'a>(text: &'a str, dir: &str) -> Option<&'a str> {
	let rest = text.strip_prefix(dir)?;
	(rest.is_empty() || rest.starts_with('/')).then_some(rest)
}

impl Vfs {
	/// The file system whose home is really at `home`, a canonical path.
	pub(super) fn new(home: &Path) -> Self {
		Self { home: home.to_path_buf() }
	}

	/// The real home.
	pub(super) fn home(&self) -> &Path {
		&self.home
	}

	/// The real path `text` names seen from the real directory `cwd`, every
	/// link followed. The last name need not exist.
	///
	/// # Errors
	/// When the path leads out of the home or through something that is no
	/// directory.
	pub(super) fn resolve(&self, cwd: &Path, text: &str) -> io::Result<PathBuf> {
		self.walk(cwd, text, true)
	}

	/// As [`Vfs::resolve`], leaving a link in last place as it is.
	pub(super) fn resolve_link(&self, cwd: &Path, text: &str) -> io::Result<PathBuf> {
		self.walk(cwd, text, text.ends_with('/'))
	}

	/// Walks `text` name by name from `cwd`.
	fn walk(&self, cwd: &Path, text: &str, follow: bool) -> io::Result<PathBuf> {
		let real = self.home.to_string_lossy();
		let (mut at, rest) = if let Some(rest) = below(text, HOME).or_else(|| below(text, &real)) {
			(self.home.clone(), rest)
		} else if text.starts_with('/') {
			return Err(outside());
		} else if text.is_empty() {
			return Err(io::ErrorKind::NotFound.into());
		} else {
			(cwd.to_path_buf(), text)
		};
		let mut names = rest
			.split('/')
			.filter(|name| !name.is_empty() && *name != ".")
			.peekable();
		while let Some(name) = names.next() {
			let last = names.peek().is_none();
			if name == ".." {
				if at == self.home || !at.pop() {
					return Err(outside());
				}
				continue;
			}
			at.push(name);
			if last && !follow {
				break;
			}
			match fs::symlink_metadata(&at) {
				Ok(meta) if meta.is_symlink() => {
					at = at.canonicalize()?;
					if !at.starts_with(&self.home) {
						return Err(outside());
					}
				},
				Ok(meta) if !last && !meta.is_dir() => {
					return Err(io::ErrorKind::NotADirectory.into());
				},
				Err(error) if !last || error.kind() != io::ErrorKind::NotFound => return Err(error),
				_ => {},
			}
		}
		Ok(at)
	}

	/// The name programs use for the real `path`.
	pub(super) fn show(&self, path: &Path) -> String {
		match path.strip_prefix(&self.home) {
			Ok(rest) if rest.as_os_str().is_empty() => HOME.to_owned(),
			Ok(rest) => format!("{HOME}/{}", rest.display()),
			Err(_) => path.display().to_string(),
		}
	}

	/// The real `path` with the home as `~`.
	pub(super) fn tilde(&self, path: &Path) -> String {
		self.show(path).replacen(HOME, "~", 1)
	}

	/// `text` with the home's real path, which programs that work on real
	/// paths print, under the name the user knows.
	pub(super) fn scrub(&self, text: &str) -> String {
		let real = self.home.to_string_lossy();
		let text = text.replace(&*real, HOME);
		// macOS and iOS also reach `/private/var` as `/var`.
		match real.strip_prefix("/private") {
			Some(short) => text.replace(short, HOME),
			None => text,
		}
	}
}

/// What a program prints about `error`, as C's `strerror` words it.
pub(super) fn why(error: &io::Error) -> String {
	use io::ErrorKind as Kind;
	if error.get_ref().is_some() {
		return error.to_string();
	}
	match error.kind() {
		Kind::NotFound => "No such file or directory",
		Kind::PermissionDenied => "Permission denied",
		Kind::AlreadyExists => "File exists",
		Kind::NotADirectory => "Not a directory",
		Kind::IsADirectory => "Is a directory",
		Kind::DirectoryNotEmpty => "Directory not empty",
		Kind::StorageFull => "No space left on device",
		Kind::InvalidInput => "Invalid argument",
		_ => return error.to_string(),
	}
	.to_owned()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	#[cfg(unix)]
	fn nothing_leads_out_of_the_home() {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path().canonicalize().unwrap();
		let home = root.join("home");
		fs::create_dir_all(home.join("a/b")).unwrap();
		fs::write(root.join("secret"), "x").unwrap();
		std::os::unix::fs::symlink(&root, home.join("up")).unwrap();
		std::os::unix::fs::symlink(home.join("a"), home.join("in")).unwrap();
		std::os::unix::fs::symlink(root.join("new"), home.join("dangling")).unwrap();
		let vfs = Vfs::new(&home);
		for path in [
			"..",
			"../secret",
			"a/../../secret",
			"/etc/passwd",
			"/",
			"up",
			"up/secret",
			"/Users/demo/../x",
			"/Users/demonstration",
			"dangling",
		] {
			assert!(vfs.resolve(&home, path).is_err(), "{path}");
		}
		assert_eq!(vfs.resolve(&home, "in/b/..").unwrap(), home.join("a"));
		assert_eq!(vfs.resolve(&home.join("a"), "/Users/demo/new").unwrap(), home.join("new"));
		assert_eq!(
			vfs.resolve(&home, home.join("a").to_str().unwrap())
				.unwrap(),
			home.join("a")
		);
		assert_eq!(vfs.resolve_link(&home, "up").unwrap(), home.join("up"));
		assert_eq!(vfs.show(&home.join("a/b")), "/Users/demo/a/b");
	}
}
