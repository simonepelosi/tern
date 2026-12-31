//! The macOS bundle's checked-in files (`assets/macos/Tern.app`), which
//! `tools/build/package-tern.sh` ships without running Tern, against what
//! `tern bundle` writes. Only on a Mac: a build declares the file types it
//! opens, and HEIF is decoded by macOS alone.
#![cfg(target_os = "macos")]

use std::{
	collections::BTreeMap,
	fs,
	path::{Path, PathBuf},
	process::Command,
};

use crate::checkout::{crate_dir, tern};

/// The text files under `dir` by relative path. The executables and icons
/// (`MacOS`, `Resources`) are packaging's to add.
fn declarations(dir: &Path) -> BTreeMap<PathBuf, String> {
	let mut found = BTreeMap::new();
	let mut pending = vec![dir.to_owned()];
	while let Some(parent) = pending.pop() {
		for entry in fs::read_dir(&parent).expect("a bundle folder") {
			let path = entry.expect("a bundle entry").path();
			if path.ends_with("MacOS") || path.ends_with("Resources") {
				continue;
			}
			if path.is_dir() {
				pending.push(path);
			} else {
				let text = fs::read_to_string(&path).expect("a bundle's text file");
				let name = path.strip_prefix(dir).expect("a path in the bundle");
				found.insert(name.to_owned(), text);
			}
		}
	}
	found
}

#[test]
fn the_checked_in_macos_bundle_declares_what_tern_bundle_writes() {
	let temp = tempfile::tempdir().expect("a temporary folder");
	crate::english_settings(temp.path());
	let exe = temp.path().join("tern");
	fs::write(&exe, "").expect("a stand-in executable");
	let status = Command::new(tern())
		.args(["bundle", "--version", "@VERSION@", "--exe"])
		.arg(&exe)
		.arg("--helper")
		.arg(&exe)
		.arg("--icns")
		.arg(crate_dir().join("assets/icon/tern.icns"))
		.arg("--out")
		.arg(temp.path())
		.env("HOME", temp.path())
		.env(tern::settings::CONFIG_DIR_ENV, temp.path())
		.env("LC_ALL", "C")
		.status()
		.expect("running tern bundle");
	assert!(status.success(), "tern bundle: {status}");

	let written = declarations(&temp.path().join("Tern.app"));
	let shipped = declarations(&crate_dir().join("assets/macos/Tern.app"));
	assert!(written.contains_key(Path::new("Contents/Info.plist")), "{:?}", written.keys());
	assert_eq!(shipped, written, "run `just tern-bundle` and commit app/tern/assets/macos");
}
