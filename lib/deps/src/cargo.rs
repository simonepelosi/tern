//! `Cargo.toml`.

use std::path::{Path, PathBuf};

use stencil_data::{Format, NodeId, Tree, Value};

use crate::Error;

/// A package field that may come from the workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Field<T> {
	/// Set here.
	Set(T),
	/// `x.workspace = true`: the workspace root's `[workspace.package]` sets
	/// it.
	Inherited,
	/// Not set.
	Missing,
}

/// `[package]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Package {
	/// `name`.
	pub name:         Option<String>,
	/// `version`.
	pub version:      Field<String>,
	/// `edition`.
	pub edition:      Field<String>,
	/// `rust-version`.
	pub rust_version: Field<String>,
	/// `license`.
	pub license:      Field<String>,
	/// `description`.
	pub description:  Field<String>,
}

/// What a feature turns on.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Enable {
	/// Another feature of this package.
	Feature(String),
	/// An optional dependency (`dep:x`, or the implicit feature of the same
	/// name).
	Dep(String),
	/// A dependency's feature (`x/f`, `x?/f` when `weak`).
	DepFeature {
		/// The dependency.
		dep:     String,
		/// Its feature.
		feature: String,
		/// `x?/f`: only if `x` is on for another reason.
		weak:    bool,
	},
}

/// A feature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Feature {
	/// Its name.
	pub name:    String,
	/// What it turns on, in file order.
	pub enables: Vec<Enable>,
}

/// Which table a dependency is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DepKind {
	/// `[dependencies]`.
	Normal,
	/// `[dev-dependencies]`.
	Dev,
	/// `[build-dependencies]`.
	Build,
}

/// Where a dependency comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
	/// A registry (`None`: crates.io).
	Registry(Option<String>),
	/// `path = "…"`.
	Path(String),
	/// `git = "…"` with its `rev`, `tag` or `branch`.
	Git {
		/// The repository.
		url: String,
		/// The `rev`, `tag` or `branch` named.
		at:  Option<String>,
	},
	/// `x.workspace = true`: the workspace root's `[workspace.dependencies]`.
	Workspace,
}

/// A dependency.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dep {
	/// Its key (the name the code uses).
	pub name:             String,
	/// `package = "…"` when renamed.
	pub package:          Option<String>,
	/// The version requirement (`None`: none written, or inherited).
	pub req:              Option<String>,
	/// Where from.
	pub source:           Source,
	/// `features`.
	pub features:         Vec<String>,
	/// `optional = true`.
	pub optional:         bool,
	/// `default-features` (`default-features = false` makes it false).
	pub default_features: bool,
	/// Its table.
	pub kind:             DepKind,
	/// `[target.'…'.dependencies]`: the target expression.
	pub target:           Option<String>,
}

/// `[workspace]`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Workspace {
	/// `members`: folders and globs.
	pub members: Vec<String>,
	/// `exclude`: folders kept out even when a glob or path takes them.
	pub exclude: Vec<String>,
	/// `[workspace.package]` fields, as written (`version`, `edition`, …).
	pub package: Vec<(String, String)>,
	/// `[workspace.dependencies]`.
	pub deps:    Vec<Dep>,
}

/// What a form shows of `Cargo.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Manifest {
	/// `[package]` (a virtual workspace has none).
	pub package:         Option<Package>,
	/// `[features]`, in file order.
	pub features:        Vec<Feature>,
	/// Every dependency, by kind then target then file order.
	pub deps:            Vec<Dep>,
	/// `[workspace]`.
	pub workspace:       Option<Workspace>,
	/// `[lints] workspace = true`.
	pub lints_inherited: bool,
}

impl Manifest {
	/// The top-level tables the form shows itself; the rest are its "More"
	/// rows.
	pub const FIELDS: &[&str] =
		&["package", "features", "dependencies", "dev-dependencies", "build-dependencies", "target"];

	/// Reads `Cargo.toml` text.
	///
	/// # Errors
	///
	/// [`Error::Syntax`] when it is not TOML.
	pub fn parse(text: &str) -> Result<Self, Error> {
		let tree = stencil_data::parse(Format::Toml, text);
		if let Some(error) = tree.errors.first() {
			let line = text[..error.span.start.min(text.len())]
				.matches('\n')
				.count()
				+ 1;
			return Err(Error::Syntax(format!("line {line}: {}", error.message)));
		}
		let doc = Doc { tree: &tree, text };
		let root = NodeId::ROOT;
		let package = doc.child(root, "package").map(|pkg| Package {
			name:         doc
				.child(pkg, "name")
				.and_then(|n| doc.str(n))
				.map(str::to_owned),
			version:      doc.field(pkg, "version"),
			edition:      doc.field(pkg, "edition"),
			rust_version: doc.field(pkg, "rust-version"),
			license:      doc.field(pkg, "license"),
			description:  doc.field(pkg, "description"),
		});
		let mut deps = Vec::new();
		for kind in [DepKind::Normal, DepKind::Dev, DepKind::Build] {
			doc.deps_of(root, kind, None, &mut deps);
			if let Some(targets) = doc.child(root, "target") {
				for (target, table) in doc.members(targets) {
					doc.deps_of(table, kind, Some(target), &mut deps);
				}
			}
		}
		let features = doc.child(root, "features").map_or_else(Vec::new, |table| {
			let names: Vec<&str> = doc.members(table).map(|(name, _)| name).collect();
			doc.members(table)
				.map(|(name, list)| Feature {
					name:    name.to_owned(),
					enables: doc
						.items(list)
						.filter_map(|item| doc.str(item))
						.map(|e| enable(e, &names, &deps))
						.collect(),
				})
				.collect()
		});
		let strings = |ws: NodeId, key: &str| {
			doc.child(ws, key).map_or_else(Vec::new, |list| {
				doc.items(list)
					.filter_map(|i| doc.str(i))
					.map(str::to_owned)
					.collect()
			})
		};
		let workspace = doc.child(root, "workspace").map(|ws| Workspace {
			members: strings(ws, "members"),
			exclude: strings(ws, "exclude"),
			package: doc.child(ws, "package").map_or_else(Vec::new, |pkg| {
				doc.members(pkg)
					.map(|(name, value)| (name.to_owned(), doc.written(value)))
					.collect()
			}),
			deps:    doc
				.child(ws, "dependencies")
				.map_or_else(Vec::new, |table| {
					doc.members(table)
						.filter_map(|(name, spec)| doc.dep(name, spec, DepKind::Normal, None))
						.collect()
				}),
		});
		let lints_inherited = doc
			.child(root, "lints")
			.and_then(|lints| doc.child(lints, "workspace"))
			.is_some_and(|w| doc.is_true(w));
		Ok(Self { package, features, deps, workspace, lints_inherited })
	}
}

/// What a feature's entry `text` turns on.
fn enable(text: &str, features: &[&str], deps: &[Dep]) -> Enable {
	if let Some(dep) = text.strip_prefix("dep:") {
		return Enable::Dep(dep.to_owned());
	}
	if let Some((dep, feature)) = text.split_once('/') {
		let (dep, weak) = dep.strip_suffix('?').map_or((dep, false), |d| (d, true));
		return Enable::DepFeature { dep: dep.to_owned(), feature: feature.to_owned(), weak };
	}
	if !features.contains(&text) && deps.iter().any(|d| d.optional && d.name == text) {
		Enable::Dep(text.to_owned())
	} else {
		Enable::Feature(text.to_owned())
	}
}

/// A parsed manifest and its text.
struct Doc<'a> {
	tree: &'a Tree,
	text: &'a str,
}

impl<'a> Doc<'a> {
	fn child(&self, id: NodeId, key: &str) -> Option<NodeId> {
		self.tree.child(id, key)
	}

	fn str(&self, id: NodeId) -> Option<&'a str> {
		match &self.tree.node(id).value {
			Value::Str(s) => Some(s.as_str()),
			_ => None,
		}
	}

	fn is_true(&self, id: NodeId) -> bool {
		matches!(self.tree.node(id).value, Value::Bool(true))
	}

	/// A map's members and their names, in file order (nothing for a
	/// non-map).
	fn members(&self, id: NodeId) -> impl Iterator<Item = (&'a str, NodeId)> + use<'a> {
		let tree = self.tree;
		let node = tree.node(id);
		let children = if matches!(node.value, Value::Map) {
			node.children.as_slice()
		} else {
			&[]
		};
		children
			.iter()
			.filter_map(move |&c| Some((tree.node(c).name()?, c)))
	}

	/// A list's items (nothing for a non-list).
	fn items(&self, id: NodeId) -> impl Iterator<Item = NodeId> + use<'a> {
		let node = self.tree.node(id);
		let children = if matches!(node.value, Value::List) {
			node.children.as_slice()
		} else {
			&[]
		};
		children.iter().copied()
	}

	/// A value as a form shows it: a string unquoted, anything else as
	/// written.
	fn written(&self, id: NodeId) -> String {
		self
			.str(id)
			.map_or_else(|| self.text[self.tree.node(id).span.clone()].to_owned(), str::to_owned)
	}

	/// A `[package]` field: set, `x.workspace = true`, or missing.
	fn field(&self, pkg: NodeId, key: &str) -> Field<String> {
		let Some(id) = self.child(pkg, key) else {
			return Field::Missing;
		};
		if matches!(self.tree.node(id).value, Value::Map) {
			if self.child(id, "workspace").is_some_and(|w| self.is_true(w)) {
				Field::Inherited
			} else {
				Field::Missing
			}
		} else {
			Field::Set(self.written(id))
		}
	}

	/// The dependencies of `kind` in `table` (the root or a target's
	/// table), appended to `out` in file order.
	fn deps_of(&self, table: NodeId, kind: DepKind, target: Option<&str>, out: &mut Vec<Dep>) {
		let keys: &[&str] = match kind {
			DepKind::Normal => &["dependencies"],
			DepKind::Dev => &["dev-dependencies", "dev_dependencies"],
			DepKind::Build => &["build-dependencies", "build_dependencies"],
		};
		for key in keys {
			if let Some(deps) = self.child(table, key) {
				out.extend(
					self
						.members(deps)
						.filter_map(|(name, spec)| self.dep(name, spec, kind, target)),
				);
			}
		}
	}

	/// Dependency `name` written as `spec` (a requirement or a table).
	fn dep(&self, name: &str, spec: NodeId, kind: DepKind, target: Option<&str>) -> Option<Dep> {
		let mut dep = Dep {
			name: name.to_owned(),
			package: None,
			req: None,
			source: Source::Registry(None),
			features: Vec::new(),
			optional: false,
			default_features: true,
			kind,
			target: target.map(str::to_owned),
		};
		match &self.tree.node(spec).value {
			Value::Str(req) => dep.req = Some(req.clone()),
			Value::Map => {
				let text = |key: &str| {
					self
						.child(spec, key)
						.and_then(|id| self.str(id))
						.map(str::to_owned)
				};
				let flag = |key: &str| self.child(spec, key).map(|id| self.is_true(id));
				dep.package = text("package");
				dep.req = text("version");
				dep.source = if flag("workspace") == Some(true) {
					Source::Workspace
				} else if let Some(path) = text("path") {
					Source::Path(path)
				} else if let Some(url) = text("git") {
					Source::Git {
						url,
						at: text("rev")
							.or_else(|| text("tag"))
							.or_else(|| text("branch")),
					}
				} else {
					Source::Registry(text("registry"))
				};
				dep.features = self.child(spec, "features").map_or_else(Vec::new, |list| {
					self
						.items(list)
						.filter_map(|i| self.str(i))
						.map(str::to_owned)
						.collect()
				});
				dep.optional = flag("optional") == Some(true);
				dep.default_features = flag("default-features")
					.or_else(|| flag("default_features"))
					.unwrap_or(true);
			},
			_ => return None,
		}
		Some(dep)
	}
}

/// A target expression as people say it: `cfg(target_os = "macos")` →
/// `macOS`, `cfg(windows)` → `Windows`, `cfg(unix)` → `Unix`,
/// `cfg(not(windows))` → `Not Windows`; a triple or anything else as
/// written.
pub fn target_label(target: &str) -> String {
	let target = target.trim();
	let Some(inner) = target
		.strip_prefix("cfg(")
		.and_then(|t| t.strip_suffix(')'))
	else {
		return target.to_owned();
	};
	let mut parser = Cfg { text: inner, at: 0 };
	match parser.expr(MAX_CFG_DEPTH) {
		Some(expr) if parser.rest().is_empty() => label(&expr, false),
		_ => target.to_owned(),
	}
}

/// How many predicates deep a `cfg(…)` is read; a deeper one stays as written.
const MAX_CFG_DEPTH: usize = 64;

/// A `cfg(…)` predicate.
enum Expr {
	/// `unix`.
	Flag(String),
	/// `target_os = "macos"`.
	Pair(String, String),
	/// `not(…)`, `all(…)`, `any(…)`.
	Call(String, Vec<Self>),
}

/// A recursive-descent reader of `cfg` predicates.
struct Cfg<'a> {
	text: &'a str,
	at:   usize,
}

impl Cfg<'_> {
	fn rest(&mut self) -> &str {
		let rest = &self.text[self.at..];
		self.at += rest.len() - rest.trim_start().len();
		&self.text[self.at..]
	}

	fn eat(&mut self, c: char) -> bool {
		let found = self.rest().starts_with(c);
		if found {
			self.at += c.len_utf8();
		}
		found
	}

	fn ident(&mut self) -> Option<String> {
		let rest = self.rest();
		let len = rest
			.find(|c: char| !(c.is_alphanumeric() || c == '_'))
			.unwrap_or(rest.len());
		if len == 0 {
			return None;
		}
		let ident = rest[..len].to_owned();
		self.at += len;
		Some(ident)
	}

	/// Reads a predicate at most `depth` deep.
	fn expr(&mut self, depth: usize) -> Option<Expr> {
		let depth = depth.checked_sub(1)?;
		let name = self.ident()?;
		if self.eat('=') {
			let rest = self.rest().strip_prefix('"')?;
			let end = rest.find('"')?;
			let value = rest[..end].to_owned();
			self.at += end + 2;
			return Some(Expr::Pair(name, value));
		}
		if !self.eat('(') {
			return Some(Expr::Flag(name));
		}
		let mut args = Vec::new();
		while !self.eat(')') {
			args.push(self.expr(depth)?);
			if !self.eat(',') && !self.rest().starts_with(')') {
				return None;
			}
		}
		Some(Expr::Call(name, args))
	}
}

/// How `expr` reads; `nested` wraps a conjunction or alternative in
/// parentheses.
fn label(expr: &Expr, nested: bool) -> String {
	match expr {
		Expr::Flag(flag) => match flag.as_str() {
			"unix" => "Unix".into(),
			"windows" => "Windows".into(),
			"test" => "Tests".into(),
			_ => flag.clone(),
		},
		Expr::Pair(key, value) => match (key.as_str(), value.as_str()) {
			("target_os", os) => os_name(os),
			("target_family", "unix") => "Unix".into(),
			("target_family", "windows") => "Windows".into(),
			("target_family", "wasm") => "Wasm".into(),
			("target_arch" | "target_env" | "target_vendor", value) => value.to_owned(),
			("target_pointer_width", bits) => format!("{bits}-bit"),
			_ => format!("{key} = \"{value}\""),
		},
		Expr::Call(name, args) => match (name.as_str(), args.as_slice()) {
			("not", [arg]) => format!("Not {}", label(arg, true)),
			("all" | "any", [arg]) => label(arg, nested),
			("all" | "any", args) => {
				let joined = args
					.iter()
					.map(|a| label(a, true))
					.collect::<Vec<_>>()
					.join(if name == "all" { " and " } else { " or " });
				if nested {
					format!("({joined})")
				} else {
					joined
				}
			},
			_ => format!("{name}(…)"),
		},
	}
}

/// An operating system's name as its makers write it.
fn os_name(os: &str) -> String {
	match os {
		"macos" => "macOS",
		"ios" => "iOS",
		"tvos" => "tvOS",
		"watchos" => "watchOS",
		"visionos" => "visionOS",
		"linux" => "Linux",
		"windows" => "Windows",
		"android" => "Android",
		"freebsd" => "FreeBSD",
		"netbsd" => "NetBSD",
		"openbsd" => "OpenBSD",
		"dragonfly" => "DragonFly BSD",
		"solaris" => "Solaris",
		"illumos" => "illumos",
		"fuchsia" => "Fuchsia",
		"redox" => "Redox",
		"haiku" => "Haiku",
		"emscripten" => "Emscripten",
		"wasi" => "WASI",
		other => return other.to_owned(),
	}
	.to_owned()
}

/// The workspace root above the package in `dir`: the nearest
/// `Cargo.toml` with a `[workspace]` table, `dir`'s own included.
pub fn workspace_root(dir: &Path) -> Option<PathBuf> {
	dir.ancestors()
		.find(|dir| {
			std::fs::read_to_string(dir.join("Cargo.toml")).is_ok_and(|text| has_workspace(&text))
		})
		.map(Path::to_path_buf)
}

/// Whether manifest `text` has a `[workspace]` table (or a
/// `[workspace.*]` one, which implies it).
fn has_workspace(text: &str) -> bool {
	text.lines().any(|line| {
		let line = line.trim_start();
		line
			.strip_prefix('[')
			.map(str::trim_start)
			.and_then(|l| l.strip_prefix("workspace"))
			.is_some_and(|rest| matches!(rest.trim_start().chars().next(), Some(']' | '.')))
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	const MEMBER: &str = r#"# The app crate.
[package]
name = "stencil-app"
version.workspace = true
edition = { workspace = true }
rust-version = "1.85"
license.workspace = true
description = "The app."

[lints]
workspace = true

[features]
default = ["gpu", "net"]
gpu = ["dep:wgpu", "stencil-ui/gpu"]
net = ["reqwest?/rustls", "tokio"]
tokio = []
tracing = ["dep:tracing"]

[dependencies]
serde = { workspace = true, features = ["derive"] }
stencil-ui = { path = "../ui" }
wgpu = { version = "24", optional = true, default-features = false }
reqwest = { version = "0.12", optional = true }
tracing = { version = "0.1", optional = true }
http = { package = "http-body", version = "1.0.1" }
fork = { git = "https://github.com/a/fork", tag = "v2" }
anyhow = "1"

[target.'cfg(target_os = "macos")'.dependencies]
objc2 = "0.6"

[target.'cfg(windows)'.dependencies]
windows-sys = { version = "0.59", features = ["Win32_Foundation"] }

[dev-dependencies]
insta = "1.40"

[target.'cfg(unix)'.dev-dependencies]
libc = "0.2"

[build-dependencies]
cc.workspace = true
"#;

	fn summary(deps: &[Dep]) -> Vec<(&str, DepKind, Option<&str>)> {
		deps
			.iter()
			.map(|d| (d.name.as_str(), d.kind, d.target.as_deref()))
			.collect()
	}

	#[test]
	fn reads_a_workspace_member() {
		let m = Manifest::parse(MEMBER).expect("parses");
		let pkg = m.package.as_ref().expect("package");
		assert_eq!(pkg.name.as_deref(), Some("stencil-app"));
		assert_eq!(pkg.version, Field::Inherited);
		assert_eq!(pkg.edition, Field::Inherited);
		assert_eq!(pkg.rust_version, Field::Set("1.85".into()));
		assert_eq!(pkg.license, Field::Inherited);
		assert_eq!(pkg.description, Field::Set("The app.".into()));
		assert!(m.lints_inherited);
		assert_eq!(m.workspace, None);

		let mac = Some(r#"cfg(target_os = "macos")"#);
		assert_eq!(summary(&m.deps), [
			("serde", DepKind::Normal, None),
			("stencil-ui", DepKind::Normal, None),
			("wgpu", DepKind::Normal, None),
			("reqwest", DepKind::Normal, None),
			("tracing", DepKind::Normal, None),
			("http", DepKind::Normal, None),
			("fork", DepKind::Normal, None),
			("anyhow", DepKind::Normal, None),
			("objc2", DepKind::Normal, mac),
			("windows-sys", DepKind::Normal, Some("cfg(windows)")),
			("insta", DepKind::Dev, None),
			("libc", DepKind::Dev, Some("cfg(unix)")),
			("cc", DepKind::Build, None),
		]);
		let dep = |name: &str| m.deps.iter().find(|d| d.name == name).expect(name);
		assert_eq!(dep("serde").source, Source::Workspace);
		assert_eq!(dep("serde").features, ["derive"]);
		assert_eq!(dep("serde").req, None);
		assert_eq!(dep("stencil-ui").source, Source::Path("../ui".into()));
		assert!(dep("wgpu").optional && !dep("wgpu").default_features);
		assert_eq!(dep("wgpu").req.as_deref(), Some("24"));
		assert_eq!(dep("http").package.as_deref(), Some("http-body"));
		assert_eq!(dep("fork").source, Source::Git {
			url: "https://github.com/a/fork".into(),
			at:  Some("v2".into()),
		});
		assert_eq!(dep("anyhow").source, Source::Registry(None));
		assert_eq!(dep("cc").source, Source::Workspace);

		let feature = |name: &str| {
			&m.features
				.iter()
				.find(|f| f.name == name)
				.expect(name)
				.enables
		};
		let names: Vec<&str> = m.features.iter().map(|f| f.name.as_str()).collect();
		assert_eq!(names, ["default", "gpu", "net", "tokio", "tracing"]);
		assert_eq!(feature("default"), &[
			Enable::Feature("gpu".into()),
			Enable::Feature("net".into())
		]);
		assert_eq!(feature("gpu"), &[Enable::Dep("wgpu".into()), Enable::DepFeature {
			dep:     "stencil-ui".into(),
			feature: "gpu".into(),
			weak:    false,
		}]);
		assert_eq!(feature("net"), &[
			Enable::DepFeature { dep: "reqwest".into(), feature: "rustls".into(), weak: true },
			Enable::Feature("tokio".into()),
		]);
	}

	#[test]
	fn reads_a_virtual_workspace() {
		let text = r#"[workspace]
resolver = "3"
members = ["crates/*", "tools/gen"]
exclude = ["vendor"]

[workspace.package]
version = "0.4.0"
edition = "2024"
authors = ["Acme"]

[workspace.dependencies]
serde = { version = "1.0.210", features = ["derive"] }
stencil-ui = { path = "crates/ui" }
"#;
		let m = Manifest::parse(text).expect("parses");
		assert_eq!(m.package, None);
		let ws = m.workspace.expect("workspace");
		assert_eq!(ws.members, ["crates/*", "tools/gen"]);
		assert_eq!(ws.exclude, ["vendor"]);
		assert_eq!(ws.package, [
			("version".into(), "0.4.0".into()),
			("edition".into(), "2024".into()),
			("authors".into(), r#"["Acme"]"#.into()),
		]);
		assert_eq!(summary(&ws.deps), [
			("serde", DepKind::Normal, None),
			("stencil-ui", DepKind::Normal, None)
		]);
		assert_eq!(ws.deps[0].req.as_deref(), Some("1.0.210"));
		assert!(m.deps.is_empty());
	}

	#[test]
	fn broken_toml_is_a_syntax_error() {
		assert!(matches!(Manifest::parse("[package\nname = 1"), Err(Error::Syntax(_))));
	}

	#[test]
	fn target_labels() {
		let cases = [
			(r#"cfg(target_os = "macos")"#, "macOS"),
			("cfg(windows)", "Windows"),
			("cfg(unix)", "Unix"),
			("cfg(not(windows))", "Not Windows"),
			(r#"cfg(not(target_os = "ios"))"#, "Not iOS"),
			(r#"cfg(any(target_os = "linux", target_os = "android"))"#, "Linux or Android"),
			(r#"cfg(all(unix, not(target_os = "macos")))"#, "Unix and Not macOS"),
			(r#"cfg(all(target_arch = "wasm32", target_os = "unknown"))"#, "wasm32 and unknown"),
			(
				r#"cfg(any(windows, all(unix, target_pointer_width = "64")))"#,
				"Windows or (Unix and 64-bit)",
			),
			("x86_64-pc-windows-msvc", "x86_64-pc-windows-msvc"),
			("cfg(broken", "cfg(broken"),
		];
		for (target, expected) in cases {
			assert_eq!(target_label(target), expected, "{target}");
		}
		let nested = |depth| format!("cfg({}unix{})", "all(".repeat(depth), ")".repeat(depth));
		assert_eq!(target_label(&nested(MAX_CFG_DEPTH - 1)), "Unix");
		for depth in [MAX_CFG_DEPTH, 100_000] {
			assert_eq!(target_label(&nested(depth)), nested(depth));
		}
	}

	#[test]
	fn finds_the_workspace_root() {
		let root = std::env::temp_dir().join(format!("stencil-deps-ws-{}", std::process::id()));
		let member = root.join("crates/app");
		std::fs::create_dir_all(&member).expect("mkdir");
		std::fs::write(root.join("Cargo.toml"), "[workspace.package]\nversion = \"1.0.0\"\n")
			.expect("write");
		std::fs::write(member.join("Cargo.toml"), "[package]\nname = \"app\"\n").expect("write");
		assert_eq!(workspace_root(&member), Some(root.clone()));
		assert_eq!(workspace_root(&root), Some(root.clone()));
		std::fs::remove_dir_all(&root).expect("cleanup");
		assert!(!has_workspace("[package]\nworkspace = \"..\"\n[workspaces]\n"));
	}
}
