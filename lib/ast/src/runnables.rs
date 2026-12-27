//! Runnable test, suite, benchmark, and entry-point detection.
//!
//! Scans the syntax tree for runnable targets (`#[test]`, `#[tokio::test]`,
//! `fn main`, JS/TS `test`/`it`/`describe`, Python `def test_*` and
//! `if __name__ == "__main__"`, Go `func Test*`/`func Benchmark*`/`func main`,
//! and shell scripts with a shebang) and synthesizes the exact command to run
//! each one in a terminal pane.

#[cfg(native)]
use std::path::Path;

#[cfg(native)]
use crate::{Lang, text::SourceText, walk};

/// Kind of runnable target shown in the editor gutter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RunnableKind {
	/// A single test case.
	Test,
	/// A test suite / module (`describe`, `mod tests`, `class Test*`).
	Suite,
	/// A program entry point (`fn main`, `func main`, `if __name__ ==
	/// "__main__"`).
	Main,
	/// A benchmark (`#[bench]`, `func Benchmark*`).
	Bench,
}

/// One runnable target detected in a source file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Runnable {
	/// Kind of target.
	pub kind:    RunnableKind,
	/// Human-readable label (e.g. `Run test foo`, `Run main`).
	pub label:   String,
	/// 0-based line where the gutter play button (`▶`) should be drawn.
	pub line:    usize,
	/// Exact shell command to execute this target.
	pub command: String,
	/// Target symbol or test name.
	pub symbol:  String,
}

/// Detects all runnable targets in `tree` over `text` for language `lang`.
#[cfg(native)]
pub fn runnables(
	tree: &tree_sitter::Tree,
	text: &impl SourceText,
	lang: Lang,
	file_path: Option<&Path>,
) -> Vec<Runnable> {
	let mut out = Vec::new();
	let root = tree.root_node();
	match lang {
		Lang::Rust => collect_rust(root, text, file_path, &mut out),
		Lang::TypeScript | Lang::Tsx | Lang::JavaScript => {
			walk::named(root, |node| {
				collect_js_ts(node, text, file_path, &mut out);
				true
			});
		},
		Lang::Python => collect_python(root, text, file_path, None, &mut out),
		Lang::Go => collect_go(root, text, &mut out),
		Lang::Bash => collect_bash(text, file_path, &mut out),
		_ => {},
	}
	out.sort_unstable_by_key(|r| r.line);
	out.dedup_by(|later, kept| later.line == kept.line);
	out
}

/// What the attributes above the next Rust item say of it.
#[cfg(native)]
#[derive(Default)]
struct RustAttrs {
	/// `#[test]` or one like it.
	test:     bool,
	/// `#[bench]`.
	bench:    bool,
	/// `#[cfg(test)]`.
	cfg_test: bool,
}

#[cfg(native)]
fn collect_rust(
	root: tree_sitter::Node<'_>,
	text: &impl SourceText,
	file_path: Option<&Path>,
	out: &mut Vec<Runnable>,
) {
	let mut cursor = root.walk();
	if !cursor.goto_first_child() {
		return;
	}
	// The modules the cursor is in, and the attributes read since the last item.
	let mut mod_stack: Vec<String> = Vec::new();
	let mut attrs = RustAttrs::default();
	loop {
		let node = cursor.node();
		if node.kind() == "attribute_item" {
			let attr = text.slice(node.start_byte()..node.end_byte());
			attrs.test |= rust_attr_is_test(&attr);
			attrs.bench |= rust_attr_is_bench(&attr);
			attrs.cfg_test |= attr.contains("cfg(test)");
		} else if node.is_named() && !node.kind().contains("comment") {
			let attrs = std::mem::take(&mut attrs);
			if let Some(name_node) = node.child_by_field_name("name") {
				let name = text.slice(name_node.start_byte()..name_node.end_byte());
				let name = name.trim();
				match node.kind() {
					"function_item" => {
						out.extend(rust_fn(node, name, &attrs, &mod_stack, file_path));
					},
					"mod_item" if node.child_by_field_name("body").is_some() => {
						if name == "tests" || attrs.cfg_test {
							let qualified = qualified_rust_path(&mod_stack, name);
							out.push(Runnable {
								kind:    RunnableKind::Suite,
								label:   format!("Run tests in {name}"),
								line:    node.start_position().row,
								command: format!("cargo test {qualified}"),
								symbol:  qualified,
							});
						}
						let name = name.to_owned();
						if enter_body(&mut cursor) {
							mod_stack.push(name);
							continue;
						}
					},
					_ => {},
				}
			}
		}
		while !cursor.goto_next_sibling() {
			// Out of the module's body, then of the module.
			if mod_stack.pop().is_none() {
				return;
			}
			cursor.goto_parent();
			cursor.goto_parent();
			attrs = RustAttrs::default();
		}
	}
}

/// Moves `cursor` from an item to the first child of its body; false, where
/// it was, when the body has none.
#[cfg(native)]
fn enter_body(cursor: &mut tree_sitter::TreeCursor<'_>) -> bool {
	if !cursor.goto_first_child() {
		return false;
	}
	loop {
		if cursor.field_name() == Some("body") {
			if cursor.goto_first_child() {
				return true;
			}
			break;
		}
		if !cursor.goto_next_sibling() {
			break;
		}
	}
	cursor.goto_parent();
	false
}

/// The test, benchmark or entry point the function `node` is, if it is one.
#[cfg(native)]
fn rust_fn(
	node: tree_sitter::Node<'_>,
	name: &str,
	attrs: &RustAttrs,
	mods: &[String],
	file_path: Option<&Path>,
) -> Option<Runnable> {
	let line = node.start_position().row;
	if attrs.test {
		let qualified = qualified_rust_path(mods, name);
		Some(Runnable {
			kind: RunnableKind::Test,
			label: format!("Run test {name}"),
			line,
			command: format!("cargo test {qualified} -- --exact --nocapture"),
			symbol: qualified,
		})
	} else if attrs.bench {
		let qualified = qualified_rust_path(mods, name);
		Some(Runnable {
			kind: RunnableKind::Bench,
			label: format!("Run bench {name}"),
			line,
			command: format!("cargo bench {qualified}"),
			symbol: qualified,
		})
	} else if name == "main" && mods.is_empty() {
		Some(Runnable {
			kind: RunnableKind::Main,
			label: "Run main".to_owned(),
			line,
			command: rust_main_command(file_path),
			symbol: "main".to_owned(),
		})
	} else {
		None
	}
}

#[cfg(native)]
fn rust_attr_is_test(attr: &str) -> bool {
	let inner = attr
		.trim()
		.strip_prefix("#[")
		.and_then(|s| s.strip_suffix(']'))
		.unwrap_or(attr)
		.trim();
	let head = inner.split('(').next().unwrap_or(inner).trim();
	head == "test"
		|| head.ends_with("::test")
		|| head == "rstest"
		|| head.ends_with("::rstest")
		|| head == "test_case"
}

#[cfg(native)]
fn rust_attr_is_bench(attr: &str) -> bool {
	let inner = attr
		.trim()
		.strip_prefix("#[")
		.and_then(|s| s.strip_suffix(']'))
		.unwrap_or(attr)
		.trim();
	let head = inner.split('(').next().unwrap_or(inner).trim();
	head == "bench" || head.ends_with("::bench")
}

#[cfg(native)]
fn qualified_rust_path(mods: &[String], name: &str) -> String {
	if mods.is_empty() {
		name.to_owned()
	} else {
		format!("{}::{name}", mods.join("::"))
	}
}

#[cfg(native)]
fn rust_main_command(file_path: Option<&Path>) -> String {
	if let Some(path) = file_path {
		let stem = path.file_stem().and_then(|s| s.to_str());
		let parent = path
			.parent()
			.and_then(|p| p.file_name())
			.and_then(|s| s.to_str());
		if let (Some(parent), Some(stem)) = (parent, stem) {
			if parent == "examples" {
				return format!("cargo run --example {stem}");
			}
			if parent == "bin" {
				return format!("cargo run --bin {stem}");
			}
		}
	}
	"cargo run".to_owned()
}

/// The test or suite the call `node` declares, if it does.
#[cfg(native)]
fn collect_js_ts(
	node: tree_sitter::Node<'_>,
	text: &impl SourceText,
	file_path: Option<&Path>,
	out: &mut Vec<Runnable>,
) {
	if node.kind() == "call_expression"
		&& let Some(func) = node.child_by_field_name("function")
	{
		let callee = text.slice(func.start_byte()..func.end_byte());
		let callee = callee.trim();
		let kind = match callee {
			"test" | "it" | "test.only" | "it.only" | "test.concurrent" | "it.concurrent" => {
				Some(RunnableKind::Test)
			},
			"describe" | "describe.only" | "suite" => Some(RunnableKind::Suite),
			_ => None,
		};
		if let Some(kind) = kind
			&& let Some(args) = node.child_by_field_name("arguments")
			&& let Some(first_arg) = args.named_child(0)
			&& first_arg.kind().contains("string")
		{
			let raw = text.slice(first_arg.start_byte()..first_arg.end_byte());
			let name = raw.trim().trim_matches(['"', '\'', '`']).to_owned();
			if !name.is_empty() {
				let escaped = shell_quote(&name);
				let file_arg = file_path
					.and_then(|p| p.file_name())
					.and_then(|n| n.to_str())
					.map_or_default(|n| format!(" {}", shell_quote(n)));
				let label = match kind {
					RunnableKind::Suite => format!("Run suite {name}"),
					_ => format!("Run test {name}"),
				};
				out.push(Runnable {
					kind,
					label,
					line: node.start_position().row,
					command: format!("bun test{file_arg} -t {escaped}"),
					symbol: name,
				});
			}
		}
	}
}

#[cfg(native)]
fn collect_python(
	node: tree_sitter::Node<'_>,
	text: &impl SourceText,
	file_path: Option<&Path>,
	class_name: Option<&str>,
	out: &mut Vec<Runnable>,
) {
	let mut cursor = node.walk();
	for child in node.named_children(&mut cursor) {
		let target = if child.kind() == "decorated_definition" {
			child.child_by_field_name("definition").unwrap_or(child)
		} else {
			child
		};
		match target.kind() {
			"function_definition" => {
				if let Some(name_node) = target.child_by_field_name("name") {
					let name = text
						.slice(name_node.start_byte()..name_node.end_byte())
						.trim()
						.to_owned();
					if name.starts_with("test_") {
						let sym = match class_name {
							Some(cls) => format!("{cls}::{name}"),
							None => name.clone(),
						};
						let file_arg = file_path
							.and_then(|p| p.file_name())
							.and_then(|n| n.to_str())
							.map_or_default(|n| format!(" {}", shell_quote(n)));
						out.push(Runnable {
							kind:    RunnableKind::Test,
							label:   format!("Run test {name}"),
							line:    target.start_position().row,
							command: format!("pytest{file_arg} -k {}", shell_quote(&name)),
							symbol:  sym,
						});
					}
				}
			},
			"class_definition" => {
				if let Some(name_node) = target.child_by_field_name("name") {
					let name = text
						.slice(name_node.start_byte()..name_node.end_byte())
						.trim()
						.to_owned();
					if name.starts_with("Test") {
						let file_arg = file_path
							.and_then(|p| p.file_name())
							.and_then(|n| n.to_str())
							.map_or_default(|n| format!(" {}", shell_quote(n)));
						out.push(Runnable {
							kind:    RunnableKind::Suite,
							label:   format!("Run suite {name}"),
							line:    target.start_position().row,
							command: format!("pytest{file_arg} -k {}", shell_quote(&name)),
							symbol:  name.clone(),
						});
					}
					if let Some(body) = target.child_by_field_name("body") {
						collect_python(body, text, file_path, Some(&name), out);
					}
				}
			},
			"if_statement" => {
				if let Some(cond) = target.child_by_field_name("condition") {
					let cond_text = text.slice(cond.start_byte()..cond.end_byte());
					if cond_text.contains("__name__") && cond_text.contains("__main__") {
						let script = file_path
							.and_then(|p| p.file_name())
							.and_then(|n| n.to_str())
							.map_or_else(|| "main.py".to_owned(), shell_quote);
						out.push(Runnable {
							kind:    RunnableKind::Main,
							label:   "Run script".to_owned(),
							line:    target.start_position().row,
							command: format!("python3 {script}"),
							symbol:  "__main__".to_owned(),
						});
					}
				}
			},
			_ => {},
		}
	}
}

#[cfg(native)]
fn collect_go(node: tree_sitter::Node<'_>, text: &impl SourceText, out: &mut Vec<Runnable>) {
	let mut cursor = node.walk();
	for child in node.named_children(&mut cursor) {
		if child.kind() != "function_declaration" {
			continue;
		}
		let Some(name_node) = child.child_by_field_name("name") else {
			continue;
		};
		let name = text
			.slice(name_node.start_byte()..name_node.end_byte())
			.trim()
			.to_owned();
		let line = child.start_position().row;
		if name.starts_with("Test") && name.len() > 4 {
			out.push(Runnable {
				kind: RunnableKind::Test,
				label: format!("Run test {name}"),
				line,
				command: format!("go test -v -run '^{name}$' ."),
				symbol: name,
			});
		} else if name.starts_with("Benchmark") && name.len() > 9 {
			out.push(Runnable {
				kind: RunnableKind::Bench,
				label: format!("Run benchmark {name}"),
				line,
				command: format!("go test -v -run '^$' -bench '^{name}$' ."),
				symbol: name,
			});
		} else if name == "main" {
			out.push(Runnable {
				kind: RunnableKind::Main,
				label: "Run main".to_owned(),
				line,
				command: "go run .".to_owned(),
				symbol: name,
			});
		}
	}
}

#[cfg(native)]
fn collect_bash(text: &impl SourceText, file_path: Option<&Path>, out: &mut Vec<Runnable>) {
	let first = text.line_text(0);
	if first.starts_with("#!") {
		let script = file_path
			.and_then(|p| p.file_name())
			.and_then(|n| n.to_str())
			.map_or_else(|| "script.sh".to_owned(), shell_quote);
		out.push(Runnable {
			kind:    RunnableKind::Main,
			label:   "Run script".to_owned(),
			line:    0,
			command: format!("bash {script}"),
			symbol:  "script".to_owned(),
		});
	}
}

#[cfg(native)]
fn shell_quote(s: &str) -> String {
	if !s.is_empty()
		&& s
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b':'))
	{
		return s.to_owned();
	}
	let escaped = s.replace('\'', "'\\''");
	format!("'{escaped}'")
}
