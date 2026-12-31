//! Workspaces on disk: the root above a package, its members found by
//! their globs, and the catalogs npm workspaces share ranges through.
//!
//! [`Workspace::cargo`] reads a Cargo workspace: `[workspace]`'s `members`
//! and `exclude`, the root package, and the path dependencies under the
//! root that Cargo makes members too. [`Workspace::npm`] reads an npm,
//! Yarn, Bun or pnpm one: `workspaces` in the root `package.json` (a list,
//! or Yarn's and Bun's `{ "packages": [...] }`) or `pnpm-workspace.yaml`,
//! with the catalogs of `pnpm-workspace.yaml`, Bun's root `package.json`
//! and Yarn's `.yarnrc.yml`. [`crate::lock::Lock::fit`] tells a lockfile's
//! members from its path packages by them.

use std::{
	collections::BTreeSet,
	fs,
	path::{Component, Path, PathBuf},
};

use serde_json::Value;
use yaml_rust::{Yaml, YamlLoader};

use crate::{
	Ecosystem,
	cargo::{self, Field, Source},
	yaml::{entries, scalar},
};

/// A workspace: its root, members and catalogs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
	/// Whose.
	pub ecosystem: Ecosystem,
	/// The root folder.
	pub root:      PathBuf,
	/// The file declaring it: the root `Cargo.toml` or `package.json`, or
	/// `pnpm-workspace.yaml`.
	pub manifest:  PathBuf,
	/// Its member globs as written (`crates/*`, `!**/test/**`).
	pub globs:     Vec<String>,
	/// Every member by folder, the root package first when it is one.
	pub members:   Vec<Member>,
	/// npm catalogs, in file order.
	pub catalogs:  Vec<Catalog>,
}

/// A member package of a [`Workspace`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
	/// Its package name (`None`: its manifest names none).
	pub name:    Option<String>,
	/// Its version, the workspace's when it inherits it.
	pub version: Option<String>,
	/// Its folder relative to the root, `/`-separated (`""`: the root).
	pub dir:     String,
}

/// Ranges npm workspace members share through `catalog:` values (pnpm,
/// Bun, Yarn).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Catalog {
	/// Its name: `default` for the unnamed `catalog`.
	pub name: String,
	/// The file setting it.
	pub file: PathBuf,
	/// Its key path in that file (`["catalogs", "react17"]`).
	pub key:  Vec<String>,
	/// Packages and their ranges, in file order.
	pub deps: Vec<(String, String)>,
}

impl Workspace {
	/// The Cargo workspace the package in `dir` belongs to: the nearest
	/// `Cargo.toml` up from `dir` with a `[workspace]`, its members read;
	/// else, as Cargo has it, the nearest package alone.
	pub fn cargo(dir: &Path) -> Option<Self> {
		let Some(root) = cargo::workspace_root(dir) else {
			return Self::lone(dir);
		};
		let manifest = root.join("Cargo.toml");
		let top = cargo::Manifest::parse(&fs::read_to_string(&manifest).ok()?).ok()?;
		let ws = top.workspace.unwrap_or_default();
		let inherited = ws
			.package
			.iter()
			.find(|(key, _)| key == "version")
			.map(|(_, v)| v.clone());
		let excluded = |dir: &str| ws.exclude.iter().any(|e| covers(e, dir));
		let mut queue = vec![String::new()];
		queue.extend(expand(&root, &ws.members, "Cargo.toml")?);
		path_deps(&mut queue, "", &ws.deps);
		let mut seen = BTreeSet::new();
		let mut members = Vec::new();
		while let Some(dir) = queue.pop() {
			if !seen.insert(dir.clone()) || (!dir.is_empty() && excluded(&dir)) {
				continue;
			}
			let path = root.join(&dir).join("Cargo.toml");
			let Some(m) = fs::read_to_string(path)
				.ok()
				.and_then(|text| cargo::Manifest::parse(&text).ok())
			else {
				continue;
			};
			let Some(pkg) = m.package else { continue };
			members.push(Member {
				name:    pkg.name,
				version: match pkg.version {
					Field::Set(v) => Some(v),
					Field::Inherited => inherited.clone(),
					Field::Missing => None,
				},
				dir:     dir.clone(),
			});
			path_deps(&mut queue, &dir, &m.deps);
		}
		members.sort_by(|a, b| a.dir.cmp(&b.dir));
		Some(Self {
			ecosystem: Ecosystem::Cargo,
			root,
			manifest,
			globs: ws.members,
			members,
			catalogs: Vec::new(),
		})
	}

	/// The nearest package up from `dir` as a workspace of one: its path
	/// dependencies are no members.
	fn lone(dir: &Path) -> Option<Self> {
		let root = dir.ancestors().find(|d| d.join("Cargo.toml").is_file())?;
		let manifest = root.join("Cargo.toml");
		let pkg = cargo::Manifest::parse(&fs::read_to_string(&manifest).ok()?)
			.ok()?
			.package?;
		let version = match pkg.version {
			Field::Set(v) => Some(v),
			_ => None,
		};
		Some(Self {
			ecosystem: Ecosystem::Cargo,
			root: root.to_path_buf(),
			manifest,
			globs: Vec::new(),
			members: vec![Member { name: pkg.name, version, dir: String::new() }],
			catalogs: Vec::new(),
		})
	}

	/// The npm workspace the package in `dir` belongs to: the nearest
	/// folder up from `dir` with `pnpm-workspace.yaml` or a `package.json`
	/// declaring `workspaces` whose members include `dir` (or that is
	/// `dir`).
	pub fn npm(dir: &Path) -> Option<Self> {
		dir.ancestors().find_map(|root| {
			let ws = Self::npm_at(root)?;
			(root == dir || ws.member_at(dir).is_some()).then_some(ws)
		})
	}

	/// The npm workspace rooted at `root`, if one is.
	fn npm_at(root: &Path) -> Option<Self> {
		let package = root.join("package.json");
		let json = fs::read_to_string(&package)
			.ok()
			.and_then(|text| crate::jsonc(&text).ok());
		let pnpm = root.join("pnpm-workspace.yaml");
		let mut catalogs = Vec::new();
		let (manifest, globs) = if let Some(doc) = read_yaml(&pnpm) {
			catalogs.extend(yaml_catalogs(&doc, &pnpm));
			// Without `packages`, the root alone.
			let globs = doc["packages"]
				.as_vec()
				.map_or_else(Vec::new, |list| list.iter().filter_map(scalar).collect());
			(pnpm, globs)
		} else {
			let globs = match json.as_ref()?.get("workspaces")? {
				Value::Object(map) => json_strings(map.get("packages")),
				list => json_strings(Some(list)),
			};
			(package.clone(), globs)
		};
		if let Some(json) = &json {
			// Bun: `catalog` and `catalogs` at the top or in `workspaces`.
			for base in [&[][..], &["workspaces"][..]] {
				let at = base.iter().try_fold(json, |v, key| v.get(key));
				if let Some(at) = at {
					catalogs.extend(json_catalogs(at, &package, base));
				}
			}
		}
		let yarnrc = root.join(".yarnrc.yml");
		if let Some(doc) = read_yaml(&yarnrc) {
			catalogs.extend(yaml_catalogs(&doc, &yarnrc));
		}
		let mut dirs = expand(root, &globs, "package.json")?;
		if package.is_file() {
			dirs.insert(String::new());
		}
		let members = dirs
			.into_iter()
			.map(|dir| {
				let json = fs::read_to_string(root.join(&dir).join("package.json"))
					.ok()
					.and_then(|text| crate::jsonc(&text).ok());
				let field = |key: &str| Some(json.as_ref()?.get(key)?.as_str()?.to_owned());
				Member { name: field("name"), version: field("version"), dir }
			})
			.collect();
		Some(Self {
			ecosystem: Ecosystem::Npm,
			root: root.to_path_buf(),
			manifest,
			globs,
			members,
			catalogs,
		})
	}

	/// The member in folder `dir`.
	pub fn member_at(&self, dir: &Path) -> Option<&Member> {
		let rel = relative(&self.root, dir)?;
		self.members.iter().find(|m| m.dir == rel)
	}

	/// The member named `name`.
	pub fn member(&self, name: &str) -> Option<&Member> {
		self
			.members
			.iter()
			.find(|m| m.name.as_deref() == Some(name))
	}

	/// The manifest of `member`: its `Cargo.toml` or `package.json`.
	pub fn manifest_of(&self, member: &Member) -> PathBuf {
		let file = match self.ecosystem {
			Ecosystem::Cargo => "Cargo.toml",
			Ecosystem::Npm => "package.json",
		};
		self.root.join(&member.dir).join(file)
	}

	/// The range catalog `name` (`default` for `catalog:`) sets for
	/// `package`, with the catalog.
	pub fn catalog(&self, name: &str, package: &str) -> Option<(&Catalog, &str)> {
		self
			.catalogs
			.iter()
			.filter(|c| c.name == name)
			.find_map(|c| {
				let (_, range) = c.deps.iter().find(|(p, _)| p == package)?;
				Some((c, range.as_str()))
			})
	}
}

/// Queues the folders of `deps`' path dependencies under the root (Cargo
/// makes those members), `from` the folder declaring them.
fn path_deps(queue: &mut Vec<String>, from: &str, deps: &[cargo::Dep]) {
	for d in deps {
		if let Source::Path(path) = &d.source {
			let dir = clean(&format!("{from}/{path}"));
			if !dir.starts_with("..") {
				queue.push(dir);
			}
		}
	}
}

/// `dir` relative to `root`, `/`-separated (`None`: not under it).
fn relative(root: &Path, dir: &Path) -> Option<String> {
	let rest = dir.strip_prefix(root).ok()?;
	let parts: Vec<&str> = rest
		.components()
		.filter_map(|c| match c {
			Component::Normal(part) => part.to_str(),
			_ => None,
		})
		.collect();
	Some(parts.join("/"))
}

/// A `/`-separated relative path with `.` and `..` resolved where they
/// can be (`a/../../b` keeps one `..`).
fn clean(path: &str) -> String {
	let mut parts: Vec<&str> = Vec::new();
	for part in path.split(['/', '\\']) {
		match part {
			"" | "." => {},
			".." if parts.last().is_some_and(|p| *p != "..") => {
				parts.pop();
			},
			part => parts.push(part),
		}
	}
	parts.join("/")
}

/// Whether Cargo's `exclude` entry `entry` covers folder `dir`: the folder
/// or one under it, or a glob matching it.
fn covers(entry: &str, dir: &str) -> bool {
	let entry = clean(entry);
	dir == entry
		|| dir
			.strip_prefix(&entry)
			.is_some_and(|rest| rest.starts_with('/'))
		|| path_match(&segments(&entry), &segments(dir))
}

/// A pattern's or path's segments.
fn segments(path: &str) -> Vec<&str> {
	path
		.split('/')
		.filter(|s| !s.is_empty() && *s != ".")
		.collect()
}

/// The folders under `root` holding `file` that `globs` take: matched by a
/// glob and by no `!` one. Globs have `*`, `?`, `[…]` within a segment,
/// `**` across segments and `{a,b}` alternatives; wildcards skip hidden
/// folders and `node_modules`.
fn expand(root: &Path, globs: &[String], file: &str) -> Option<BTreeSet<String>> {
	let mut found = BTreeSet::new();
	let mut negated = Vec::new();
	for glob in globs {
		let glob = glob.trim();
		match glob.strip_prefix('!') {
			// Missing a negative pattern would silently admit excluded packages.
			Some(neg) => negated.extend(braces(neg)?),
			None => {
				let Some(names) = braces(glob) else {
					continue;
				};
				for alt in names {
					walk(root, "", &segments(&alt), file, &mut found);
				}
			},
		}
	}
	found.retain(|dir| {
		!negated
			.iter()
			.any(|neg| path_match(&segments(neg), &segments(dir)))
	});
	Some(found)
}

/// Collects into `out` the folders under `root`'s `rel` that `segs`
/// reach and that hold `file`.
fn walk(root: &Path, rel: &str, segs: &[&str], file: &str, out: &mut BTreeSet<String>) {
	let dir = root.join(rel);
	let Some((&seg, rest)) = segs.split_first() else {
		if dir.join(file).is_file() {
			out.insert(clean(rel));
		}
		return;
	};
	let child = |name: &str| {
		if rel.is_empty() {
			name.to_owned()
		} else {
			format!("{rel}/{name}")
		}
	};
	if seg == "**" {
		walk(root, rel, rest, file, out);
		for name in subdirs(&dir, false) {
			walk(root, &child(&name), segs, file, out);
		}
	} else if !seg.contains(['*', '?', '[']) {
		if dir.join(seg).is_dir() {
			walk(root, &child(seg), rest, file, out);
		}
	} else {
		for name in subdirs(&dir, seg.starts_with('.')) {
			if wildmatch(seg, &name) {
				walk(root, &child(&name), rest, file, out);
			}
		}
	}
}

/// The folders in `dir` by name, hidden ones only when `hidden`, never
/// `node_modules` or `bower_components`.
fn subdirs(dir: &Path, hidden: bool) -> Vec<String> {
	let Ok(read) = fs::read_dir(dir) else {
		return Vec::new();
	};
	read
		.filter_map(Result::ok)
		.filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
		.filter_map(|e| e.file_name().into_string().ok())
		.filter(|name| {
			(hidden || !name.starts_with('.')) && name != "node_modules" && name != "bower_components"
		})
		.collect()
}

/// Whether path `path` matches `pattern`, both as segments; `**` takes
/// any number of segments.
fn path_match(pattern: &[&str], path: &[&str]) -> bool {
	match pattern.split_first() {
		None => path.is_empty(),
		Some((&"**", rest)) => (0..=path.len()).any(|i| path_match(rest, &path[i..])),
		Some((seg, rest)) => path
			.split_first()
			.is_some_and(|(name, after)| wildmatch(seg, name) && path_match(rest, after)),
	}
}

/// Whether segment `name` matches `pattern` (`*`, `?`, `[a-z]`, `[!x]`).
fn wildmatch(pattern: &str, name: &str) -> bool {
	let pattern: Vec<char> = pattern.chars().collect();
	let name: Vec<char> = name.chars().collect();
	wild(&pattern, &name)
}

fn wild(mut pattern: &[char], mut name: &[char]) -> bool {
	// Only the most recent star needs to absorb more characters. Going
	// back to an earlier star would try the same suffixes again.
	let mut star = None;
	while let Some((&c, tail)) = name.split_first() {
		let next = match pattern.split_first() {
			Some(('*', rest)) => {
				star = Some((rest, name));
				pattern = rest;
				continue;
			},
			Some(('?', rest)) => Some(rest),
			Some(('[', rest)) => match class(rest) {
				Some((set, after)) => set(c).then_some(after),
				None => (c == '[').then_some(rest),
			},
			Some((&literal, rest)) if literal == c => Some(rest),
			_ => None,
		};
		if let Some(rest) = next {
			pattern = rest;
			name = tail;
		} else if let Some((rest, [_, remaining @ ..])) = star {
			pattern = rest;
			name = remaining;
			star = Some((rest, remaining));
		} else {
			return false;
		}
	}
	pattern.iter().all(|&c| c == '*')
}

/// A `[…]` class (`pattern` follows the `[`): what it takes and the
/// pattern after its `]`.
fn class(pattern: &[char]) -> Option<(impl Fn(char) -> bool + '_, &[char])> {
	let (negated, body) = match pattern.first() {
		Some('!' | '^') => (true, &pattern[1..]),
		_ => (false, pattern),
	};
	// A `]` first is part of the class.
	let end = body.iter().skip(1).position(|&c| c == ']')? + 1;
	let set = &body[..end];
	let takes = move |c: char| {
		let mut i = 0;
		let mut hit = false;
		while i < set.len() {
			if i + 2 < set.len() && set[i + 1] == '-' {
				hit |= (set[i]..=set[i + 2]).contains(&c);
				i += 3;
			} else {
				hit |= set[i] == c;
				i += 1;
			}
		}
		hit != negated
	};
	Some((takes, &body[end + 1..]))
}

/// `{a,b}` alternatives expanded, nested ones too (`{apps,packages}/*`).
fn braces(glob: &str) -> Option<Vec<String>> {
	// Reject the entire pattern rather than returning an arbitrary prefix
	// of the workspace. Limit intermediate strings as well as final names.
	let mut bytes = 1usize << 20;
	let mut out = Vec::new();
	let mut pending = vec![glob.to_owned()];
	while let Some(pattern) = pending.pop() {
		let left = 1024 - pending.len() - out.len();
		let Some(cuts) = alternatives(&pattern, left).ok()? else {
			out.push(pattern);
			continue;
		};
		let head = &pattern[..cuts[0]];
		let tail = &pattern[cuts[cuts.len() - 1] + 1..];
		for &[a, b] in cuts.array_windows().rev() {
			let part = &pattern[a + 1..b];
			let len = head.len() + part.len() + tail.len();
			bytes = bytes.checked_sub(len)?;
			pending.push(format!("{head}{part}{tail}"));
		}
	}
	Some(out)
}

fn alternatives(glob: &str, left: usize) -> Result<Option<Vec<usize>>, ()> {
	let Some(open) = glob.find('{') else {
		return Ok(None);
	};
	let mut depth = 0;
	let mut commas = Vec::new();
	let mut close = None;
	for (i, c) in glob[open..].char_indices() {
		match c {
			'{' => depth += 1,
			'}' => {
				depth -= 1;
				if depth == 0 {
					close = Some(open + i);
					break;
				}
			},
			',' if depth == 1 && commas.len() < left => commas.push(open + i),
			_ => {},
		}
	}
	let Some(close) = close.filter(|_| !commas.is_empty()) else {
		return Ok(None);
	};
	if commas.len() >= left {
		return Err(());
	}
	commas.insert(0, open);
	commas.push(close);
	Ok(Some(commas))
}

/// A YAML file's first document.
fn read_yaml(path: &Path) -> Option<Yaml> {
	let text = fs::read_to_string(path).ok()?;
	YamlLoader::load_from_str(&text).ok()?.into_iter().next()
}

/// `catalog` and `catalogs` of a `pnpm-workspace.yaml` or `.yarnrc.yml`.
fn yaml_catalogs(doc: &Yaml, file: &Path) -> Vec<Catalog> {
	let ranges = |map: &Yaml| -> Vec<(String, String)> {
		entries(map)
			.filter_map(|(name, range)| Some((name, scalar(range)?)))
			.collect()
	};
	let mut out = Vec::new();
	if doc["catalog"].as_hash().is_some() {
		out.push(Catalog {
			name: "default".into(),
			file: file.to_path_buf(),
			key:  vec!["catalog".into()],
			deps: ranges(&doc["catalog"]),
		});
	}
	for (name, map) in entries(&doc["catalogs"]) {
		out.push(Catalog {
			key: vec!["catalogs".into(), name.clone()],
			name,
			file: file.to_path_buf(),
			deps: ranges(map),
		});
	}
	out
}

/// Bun's `catalog` and `catalogs` in `at`, the object at key path `base`
/// of `file`.
fn json_catalogs(at: &Value, file: &Path, base: &[&str]) -> Vec<Catalog> {
	let ranges = |map: &Value| -> Vec<(String, String)> {
		map.as_object()
			.into_iter()
			.flatten()
			.filter_map(|(name, range)| Some((name.clone(), range.as_str()?.to_owned())))
			.collect()
	};
	let key =
		|rest: &[&str]| -> Vec<String> { base.iter().chain(rest).map(|&k| k.to_owned()).collect() };
	let mut out = Vec::new();
	if let Some(map) = at.get("catalog").filter(|m| m.is_object()) {
		out.push(Catalog {
			name: "default".into(),
			file: file.to_path_buf(),
			key:  key(&["catalog"]),
			deps: ranges(map),
		});
	}
	for (name, map) in at
		.get("catalogs")
		.and_then(Value::as_object)
		.into_iter()
		.flatten()
	{
		out.push(Catalog {
			name: name.clone(),
			file: file.to_path_buf(),
			key:  key(&["catalogs", name]),
			deps: ranges(map),
		});
	}
	out
}

/// A JSON array's strings.
fn json_strings(value: Option<&Value>) -> Vec<String> {
	value
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.filter_map(|v| Some(v.as_str()?.to_owned()))
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A scratch folder holding `files` (path, text), removed on drop.
	struct Tree(PathBuf);

	impl Tree {
		fn new(name: &str, files: &[(&str, &str)]) -> Self {
			let root =
				std::env::temp_dir().join(format!("stencil-deps-ws-{name}-{}", std::process::id()));
			let _ = fs::remove_dir_all(&root);
			for (path, text) in files {
				let path = root.join(path);
				fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
				fs::write(path, text).expect("write");
			}
			Self(root)
		}
	}

	impl Drop for Tree {
		fn drop(&mut self) {
			let _ = fs::remove_dir_all(&self.0);
		}
	}

	fn summary(ws: &Workspace) -> Vec<(String, String, String)> {
		ws.members
			.iter()
			.map(|m| {
				(
					m.dir.clone(),
					m.name.clone().unwrap_or_default(),
					m.version.clone().unwrap_or_default(),
				)
			})
			.collect()
	}

	fn crate_toml(name: &str, extra: &str) -> String {
		format!("[package]\nname = \"{name}\"\nversion.workspace = true\n{extra}")
	}

	#[test]
	fn cargo_members_follow_globs_excludes_and_path_dependencies() {
		let a = crate_toml("a", "[dependencies]\ninner = { path = \"../../libs/inner\" }\n");
		let gen_ = "[package]\nname = \"gen\"\nversion = \"0.0.1\"\n";
		let t = Tree::new("cargo", &[
			(
				"Cargo.toml",
				"[workspace]\nmembers = [\"crates/*\", \"tools/gen\"]\nexclude = \
				 [\"crates/skip\"]\n\n[workspace.package]\nversion = \
				 \"0.3.0\"\n\n[workspace.dependencies]\nlocal = { path = \"libs/local\" \
				 }\n\n[patch.crates-io]\nmio = { path = \"vendor/mio\" }\n",
			),
			("crates/a/Cargo.toml", &a),
			("crates/skip/Cargo.toml", &crate_toml("skip", "")),
			("crates/empty/README.md", ""),
			("tools/gen/Cargo.toml", gen_),
			("libs/local/Cargo.toml", &crate_toml("local", "")),
			("libs/inner/Cargo.toml", &crate_toml("inner", "")),
			("vendor/mio/Cargo.toml", "[package]\nname = \"mio\"\nversion = \"1.0.0\"\n"),
		]);
		let ws = Workspace::cargo(&t.0.join("crates/a")).expect("workspace");
		assert_eq!(ws.root, t.0);
		assert_eq!(summary(&ws), [
			("crates/a".into(), "a".into(), "0.3.0".into()),
			("libs/inner".into(), "inner".into(), "0.3.0".into()),
			("libs/local".into(), "local".into(), "0.3.0".into()),
			("tools/gen".into(), "gen".into(), "0.0.1".into()),
		]);
		assert_eq!(ws.member("gen").map(|m| m.dir.as_str()), Some("tools/gen"));
		assert_eq!(ws.manifest_of(&ws.members[0]), t.0.join("crates/a/Cargo.toml"));
		assert!(ws.member_at(&t.0.join("vendor/mio")).is_none());
	}

	#[test]
	fn a_root_package_is_a_member() {
		let t = Tree::new("cargo-root", &[
			("Cargo.toml", "[package]\nname = \"app\"\nversion = \"1.0.0\"\n\n[workspace]\n"),
			("src/main.rs", ""),
		]);
		let ws = Workspace::cargo(&t.0).expect("workspace");
		assert_eq!(summary(&ws), [(String::new(), "app".into(), "1.0.0".into())]);
	}

	#[test]
	fn a_package_without_a_workspace_is_one_alone() {
		let t = Tree::new("cargo-lone", &[
			(
				"Cargo.toml",
				"[package]\nname = \"tool\"\nversion = \"0.2.0\"\n\n[dependencies]\nhelper = { path = \
				 \"helper\" }\n",
			),
			("helper/Cargo.toml", "[package]\nname = \"helper\"\nversion = \"0.1.0\"\n"),
		]);
		let ws = Workspace::cargo(&t.0.join("helper")).expect("workspace");
		assert_eq!(summary(&ws), [(String::new(), "helper".into(), "0.1.0".into())]);
		let ws = Workspace::cargo(&t.0).expect("workspace");
		assert_eq!(ws.root, t.0);
		assert_eq!(summary(&ws), [(String::new(), "tool".into(), "0.2.0".into())]);
	}

	#[test]
	fn pnpm_members_and_catalogs() {
		let t = Tree::new("pnpm", &[
			(
				"pnpm-workspace.yaml",
				"packages:\n  - packages/*\n  - 'apps/**'\n  - '!**/test/**'\ncatalog:\n  react: \
				 ^18.3.1\n  typescript: 5.6.2\ncatalogs:\n  react17:\n    react: ^17.0.2\n",
			),
			("package.json", r#"{"name": "root", "private": true}"#),
			("packages/ui/package.json", r#"{"name": "@acme/ui", "version": "1.2.0"}"#),
			("packages/docs/README.md", ""),
			("apps/web/package.json", r#"{"name": "web"}"#),
			("apps/group/admin/package.json", r#"{"name": "admin", "version": "0.1.0"}"#),
			("apps/test/e2e/package.json", r#"{"name": "e2e"}"#),
			("apps/node_modules/dep/package.json", r#"{"name": "dep"}"#),
			("apps/.cache/x/package.json", r#"{"name": "hidden"}"#),
		]);
		let ws = Workspace::npm(&t.0.join("packages/ui")).expect("workspace");
		assert_eq!(ws.manifest, t.0.join("pnpm-workspace.yaml"));
		assert_eq!(summary(&ws), [
			(String::new(), "root".into(), String::new()),
			("apps/group/admin".into(), "admin".into(), "0.1.0".into()),
			("apps/web".into(), "web".into(), String::new()),
			("packages/ui".into(), "@acme/ui".into(), "1.2.0".into()),
		]);
		let (c, range) = ws.catalog("default", "react").expect("default catalog");
		assert_eq!((c.key.as_slice(), range), (&["catalog".to_owned()][..], "^18.3.1"));
		let (c, range) = ws.catalog("react17", "react").expect("named catalog");
		assert_eq!(c.key, ["catalogs", "react17"]);
		assert_eq!(range, "^17.0.2");
		assert!(ws.catalog("react17", "typescript").is_none());
		// A folder no glob takes belongs to no workspace.
		assert!(Workspace::npm(&t.0.join("apps/test/e2e")).is_none());
	}

	#[test]
	fn bun_and_yarn_workspaces_with_catalogs() {
		let t = Tree::new("bun", &[
			(
				"package.json",
				r#"{
					"name": "mono",
					"catalog": { "zod": "^3.23.8" },
					"workspaces": {
						"packages": ["{apps,packages}/*"],
						"catalogs": { "testing": { "vitest": "^2.1.0" } },
					},
				}"#,
			),
			(".yarnrc.yml", "catalogs:\n  legacy:\n    lodash: ^3.10.1\n"),
			("apps/site/package.json", r#"{"name": "site"}"#),
			("packages/core/package.json", r#"{"name": "@mono/core", "version": "2.0.0"}"#),
		]);
		let ws = Workspace::npm(&t.0.join("apps/site")).expect("workspace");
		assert_eq!(ws.manifest, t.0.join("package.json"));
		assert_eq!(ws.globs, ["{apps,packages}/*"]);
		let dirs: Vec<&str> = ws.members.iter().map(|m| m.dir.as_str()).collect();
		assert_eq!(dirs, ["", "apps/site", "packages/core"]);
		assert_eq!(
			ws.catalog("default", "zod")
				.map(|(c, r)| (c.key.clone(), r)),
			Some((vec!["catalog".to_owned()], "^3.23.8"))
		);
		assert_eq!(
			ws.catalog("testing", "vitest")
				.map(|(c, r)| (c.key.clone(), r)),
			Some((
				vec!["workspaces".to_owned(), "catalogs".to_owned(), "testing".to_owned()],
				"^2.1.0"
			))
		);
		let (c, r) = ws.catalog("legacy", "lodash").expect("yarn catalog");
		assert_eq!((c.file.clone(), r), (t.0.join(".yarnrc.yml"), "^3.10.1"));
	}

	#[test]
	fn npm_workspace_list_and_no_workspace() {
		let t = Tree::new("npm", &[
			("package.json", r#"{"name": "top", "workspaces": ["packages/a", "./packages/b/"]}"#),
			("packages/a/package.json", r#"{"name": "a"}"#),
			("packages/b/package.json", r#"{"name": "b"}"#),
			("solo/package.json", r#"{"name": "solo"}"#),
		]);
		let ws = Workspace::npm(&t.0.join("packages/b")).expect("workspace");
		let names: Vec<&str> = ws
			.members
			.iter()
			.filter_map(|m| m.name.as_deref())
			.collect();
		assert_eq!(names, ["top", "a", "b"]);
		assert!(Workspace::npm(&t.0.join("solo")).is_none());
		assert_eq!(Workspace::npm(&t.0).map(|w| w.root), Some(t.0.clone()));
	}

	#[test]
	fn excessive_workspace_globs_do_not_leak_members() {
		let t = Tree::new("limits", &[("a/package.json", "{}"), ("b/package.json", "{}")]);
		let large = format!("{{a,{}}}", "x".repeat(1 << 20));
		let found = expand(&t.0, &[large, "b".into()], "package.json").unwrap();
		assert_eq!(found, BTreeSet::from(["b".to_owned()]));
		let neg = format!("!{{a,{}}}", "x,".repeat(1024));
		assert!(expand(&t.0, &["*".into(), neg], "package.json").is_none());
	}

	#[test]
	fn workspace_patterns_do_not_return_partial_products() {
		let names = braces(&"{a,b}".repeat(10)).unwrap();
		assert_eq!(names.len(), 1024);
		assert_eq!(names[0], "aaaaaaaaaa");
		assert_eq!(names[1023], "bbbbbbbbbb");
		assert!(braces(&"{a,b}".repeat(11)).is_none());
		let unmatched = format!("{{{}", "a,".repeat(1100));
		assert_eq!(braces(&unmatched).unwrap(), [unmatched]);
		assert!(!wildmatch(&format!("{}b", "*a".repeat(25)), &"a".repeat(40)));
		assert!(wildmatch("*a*[0-9]?", "data-set-7β"));
	}

	#[test]
	fn globs() {
		for (pattern, name, hit) in [
			("*", "anything", true),
			("pkg-?", "pkg-a", true),
			("pkg-?", "pkg-ab", false),
			("[abc]*", "beta", true),
			("[!abc]*", "beta", false),
			("[a-f]x", "dx", true),
			("[a-f]x", "gx", false),
			("[]]", "]", true),
			("[oops", "[oops", true),
			("*.js", "index.ts", false),
		] {
			assert_eq!(wildmatch(pattern, name), hit, "{pattern} ~ {name}");
		}
		assert!(path_match(&["**", "test", "**"], &["a", "test"]));
		assert!(path_match(&["packages", "*"], &["packages", "x"]));
		assert!(!path_match(&["packages", "*"], &["packages", "x", "y"]));
		assert_eq!(braces("{apps,packages/{a,b}}/*").unwrap(), [
			"apps/*",
			"packages/a/*",
			"packages/b/*"
		]);
		assert_eq!(braces("lit{eral}").unwrap(), ["lit{eral}"]);
		assert_eq!(clean("crates/a/../../libs/./x"), "libs/x");
		assert_eq!(clean("../x"), "../x");
		assert!(covers("vendor/*", "vendor/mio"));
		assert!(covers("vendor", "vendor/mio/sub"));
		assert!(!covers("vendor", "vendored"));
	}
}
