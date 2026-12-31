//! Tree-sitter structural engine for Stencil editors.
//!
//! Provides:
//! - Linked core grammars (Rust, TypeScript/TSX, JavaScript, Python, Go, C,
//!   C++, CSS, HTML, JSON, TOML, YAML, Bash, Markdown, Java, Diff, Regex).
//! - On-demand WebAssembly grammar downloading and loading targeting
//!   `stencil-hq/wasm-grammars` (on desktop targets; cleanly stubbed on
//!   `wasm32`).
//! - Background incremental parsing via [`TreeTracker`] backed by
//!   [`stencil_textbuf::Rope`] and [`stencil_textbuf::ChangeSet`].
//! - Structural queries: AST folding ([`folds`]), smart selection expansion
//!   ([`expand_selection`]), hierarchical symbol outlines ([`outline`]),
//!   enclosing scope stacks for Sticky Scroll & Symbol Breadcrumbs
//!   ([`enclosing_scopes`]), and gutter runnable detection ([`runnables`]).

pub mod expand;
pub mod fold;
pub mod grammar;
pub mod language;
pub mod outline;
#[cfg(native)]
pub mod parsers;
pub mod runnables;
pub mod scopes;
pub mod text;
pub mod tracker;
#[cfg(native)]
mod walk;
pub mod wasm_grammars;

#[cfg(native)]
pub use self::{
	expand::{expand_chain, expand_selection},
	fold::folds,
	grammar::{
		GrammarSource, clear_download_backoff, decompress_and_verify, download_grammar,
		download_grammar_async, parse, parse_rope, verify_wasm_bytes,
	},
	outline::outline,
	runnables::runnables,
	scopes::enclosing_scopes,
	tracker::{ParsedTree, changeset_to_input_edits},
};
pub use self::{
	fold::{FoldKind, FoldRange},
	grammar::{DEFAULT_GRAMMARS_URL, GrammarError, WasmGrammar, grammar_dir, set_grammar_dir},
	language::Lang,
	outline::{OutlineSymbol, SymbolKind, flatten},
	runnables::{Runnable, RunnableKind},
	scopes::ScopeHeader,
	text::SourceText,
	tracker::TreeTracker,
};

/// Parses `source` synchronously as `lang` (for one-off queries and tests).
#[cfg(native)]
pub fn parse_str(lang: Lang, source: &str) -> Result<Option<tree_sitter::Tree>, GrammarError> {
	let language = lang.grammar().load()?;
	grammar::parse(&language, source, None)
}

#[cfg(all(test, native))]
mod tests {
	use std::{path::Path, time::Duration};

	use stencil_textbuf::{ChangeSet, Rope};
	use stencil_thread::Wake;

	use super::*;

	#[test]
	fn language_inference_covers_core_and_special_filenames() {
		assert_eq!(Lang::from_path(Path::new("src/main.rs")), Some(Lang::Rust));
		assert_eq!(Lang::from_path(Path::new("app.tsx")), Some(Lang::Tsx));
		assert_eq!(Lang::from_path(Path::new("index.ts")), Some(Lang::TypeScript));
		assert_eq!(Lang::from_path(Path::new("script.py")), Some(Lang::Python));
		assert_eq!(Lang::from_path(Path::new("server.go")), Some(Lang::Go));
		assert_eq!(Lang::from_path(Path::new("config.json")), Some(Lang::Json));
		assert_eq!(Lang::from_path(Path::new("Makefile")), Some(Lang::Make));
		assert_eq!(Lang::from_path(Path::new("Justfile")), Some(Lang::Just));
		assert_eq!(Lang::from_path(Path::new("Dockerfile.dev")), Some(Lang::Dockerfile));
		assert_eq!(Lang::from_path(Path::new(".zshrc")), Some(Lang::Bash));
		assert_eq!(Lang::from_path(Path::new("kernel.C")), Some(Lang::Cpp));
		for cpp_mod in ["mod.cppm", "mod.ixx", "mod.mxx", "mod.ccm", "mod.cxxm"] {
			assert_eq!(Lang::from_path(Path::new(cpp_mod)), Some(Lang::Cpp), "{cpp_mod}");
		}
		assert_eq!(Lang::from_alias("ts"), Some(Lang::TypeScript));
		assert_eq!(Lang::from_alias("golang"), Some(Lang::Go));
		assert!(Lang::Rust.is_builtin());
		assert!(!Lang::Zig.is_builtin());
		assert!(Lang::Zig.wasm_grammar().is_some());
	}

	#[test]
	fn incremental_tracker_reparses_after_edits() {
		let src = "fn alpha() {\n    let x = 1;\n}\n";
		let mut rope = Rope::from(src);
		let mut tracker = TreeTracker::start(
			Some(Lang::Rust),
			Some("test.rs".to_owned()),
			0,
			rope.snapshot(),
			Wake::Noop,
		);
		assert!(tracker.wait_for(0, Duration::from_secs(5)));
		let outline0 = tracker.outline(0, &rope).expect("outline v0");
		assert_eq!(outline0.len(), 1);
		assert_eq!(outline0[0].name, "alpha");

		// Apply an edit adding a second function.
		let before = rope.snapshot();
		let insert_at = rope.len();
		let added = "\npub fn beta() {\n    let y = 2;\n}\n";
		let changes = ChangeSet::insert(before.len(), insert_at, added);
		changes.apply(&mut rope);
		tracker.edit(1, &before, &rope, &changes);

		assert!(tracker.wait_for(1, Duration::from_secs(5)));
		let outline1 = tracker.outline(1, &rope).expect("outline v1");
		let names: Vec<&str> = outline1.iter().map(|s| s.name.as_str()).collect();
		assert_eq!(names, ["alpha", "beta"]);
		assert!(!tracker.tree_at(1).unwrap().tree.root_node().has_error());

		// Apply an in-place edit renaming `alpha` -> `gamma` inside the existing
		// text.
		let before2 = rope.snapshot();
		let start = src.find("alpha").unwrap();
		let changes2 = ChangeSet::replace(before2.len(), start..start + 5, "gamma");
		changes2.apply(&mut rope);
		tracker.edit(2, &before2, &rope, &changes2);

		assert!(tracker.wait_for(2, Duration::from_secs(5)));
		let outline2 = tracker.outline(2, &rope).expect("outline v2");
		let names2: Vec<&str> = outline2.iter().map(|s| s.name.as_str()).collect();
		assert_eq!(names2, ["gamma", "beta"]);
	}

	#[test]
	fn shared_parse_workers() {
		// In the app, highlighting warms this pool before a window opens.
		stencil_thread::pool(stencil_thread::Qos::User);
		let first_text = Rope::from("fn first() {}");
		let mut first =
			TreeTracker::start(Some(Lang::Rust), None, 0, first_text.snapshot(), Wake::Noop);
		let timeout = Duration::from_secs(2);
		assert!(first.wait_for(0, timeout), "first document did not parse");

		let mut second_text = Rope::from("fn second() {}");
		let before = second_text.snapshot();
		let mut second = TreeTracker::start(Some(Lang::Rust), None, 0, before.snapshot(), Wake::Noop);
		let changes = ChangeSet::replace(before.len(), 3..9, "updated");
		changes.apply(&mut second_text);
		second.edit(1, &before, &second_text, &changes);
		assert!(second.wait_for(1, timeout), "editing a second document did not parse");

		assert_eq!(first.outline(0, &first_text).unwrap()[0].name, "first");
		assert_eq!(second.outline(1, &second_text).unwrap()[0].name, "updated");
	}

	#[test]
	fn ast_folds_work_across_rust_ts_python_go_and_json() {
		// Rust: imports, struct, impl, fn, block comment.
		let rust_src = "\
use std::fmt;
use std::io;

/*
 * doc block
 */
pub struct Foo {
    pub x: i32,
}

impl Foo {
    pub fn bar(&self) -> i32 {
        match self.x {
            0 => 1,
            _ => self.x,
        }
    }
}
";
		let tree = parse_str(Lang::Rust, rust_src).unwrap().unwrap();
		let rs_folds = folds(&tree, &rust_src);
		let rs_pairs: Vec<(usize, usize, FoldKind)> = rs_folds
			.iter()
			.map(|f| (f.start_line, f.end_line, f.kind))
			.collect();
		assert!(rs_pairs.contains(&(0, 1, FoldKind::Imports)), "imports fold: {rs_pairs:?}");
		assert!(rs_pairs.contains(&(3, 5, FoldKind::Comment)), "comment fold: {rs_pairs:?}");
		assert!(rs_pairs.contains(&(6, 8, FoldKind::Code)), "struct fold: {rs_pairs:?}");
		assert!(rs_pairs.contains(&(10, 17, FoldKind::Code)), "impl fold: {rs_pairs:?}");
		assert!(rs_pairs.contains(&(11, 16, FoldKind::Code)), "fn fold: {rs_pairs:?}");
		assert!(rs_pairs.contains(&(12, 15, FoldKind::Code)), "match fold: {rs_pairs:?}");

		// TypeScript: class + method + arrow.
		let ts_src = "\
export class Service {
    fetch() {
        return {
            ok: true,
        };
    }
}
";
		let tree = parse_str(Lang::TypeScript, ts_src).unwrap().unwrap();
		let ts_folds = folds(&tree, &ts_src);
		assert!(
			ts_folds
				.iter()
				.any(|f| f.start_line == 0 && f.end_line == 6)
		);
		assert!(
			ts_folds
				.iter()
				.any(|f| f.start_line == 1 && f.end_line == 5)
		);

		// Python: class + def.
		let py_src = "\
class Runner:
    def run(self):
        x = 1
        return x
";
		let tree = parse_str(Lang::Python, py_src).unwrap().unwrap();
		let py_folds = folds(&tree, &py_src);
		assert!(
			py_folds
				.iter()
				.any(|f| f.start_line == 0 && f.end_line == 3)
		);
		assert!(
			py_folds
				.iter()
				.any(|f| f.start_line == 1 && f.end_line == 3)
		);

		// Go: func + struct.
		let go_src = "\
package main

type Point struct {
\tX int
\tY int
}

func main() {
\tp := Point{1, 2}
\t_ = p
}
";
		let tree = parse_str(Lang::Go, go_src).unwrap().unwrap();
		let go_folds = folds(&tree, &go_src);
		assert!(
			go_folds
				.iter()
				.any(|f| f.start_line == 2 && f.end_line == 5)
		);
		assert!(
			go_folds
				.iter()
				.any(|f| f.start_line == 7 && f.end_line == 10)
		);

		// JSON: nested objects & arrays.
		let json_src = "{\n  \"a\": {\n    \"b\": [\n      1,\n      2\n    ]\n  }\n}\n";
		let tree = parse_str(Lang::Json, json_src).unwrap().unwrap();
		let json_folds = folds(&tree, &json_src);
		assert!(
			json_folds
				.iter()
				.any(|f| f.start_line == 0 && f.end_line == 7)
		);
		assert!(
			json_folds
				.iter()
				.any(|f| f.start_line == 1 && f.end_line == 6)
		);
		assert!(
			json_folds
				.iter()
				.any(|f| f.start_line == 2 && f.end_line == 5)
		);
	}

	#[test]
	fn ast_expand_selection_climbs_syntax_ancestors() {
		let src = "fn greet() {\n    let msg = \"hello world\";\n}\n";
		let tree = parse_str(Lang::Rust, src).unwrap().unwrap();
		let pos = src.find("hello").unwrap() + 1;
		let chain = expand_chain(&tree, &src, pos..pos);
		let slices: Vec<&str> = chain.iter().map(|r| &src[r.clone()]).collect();
		assert!(slices.contains(&"hello world"), "string contents: {slices:?}");
		assert!(slices.contains(&"\"hello world\""), "string literal: {slices:?}");
		assert!(slices.contains(&"let msg = \"hello world\";"), "let statement: {slices:?}");
		assert!(slices.last() == Some(&src), "reaches full source: {slices:?}");
		// Strictly increasing sizes.
		for w in chain.windows(2) {
			assert!(w[1].start <= w[0].start && w[0].end <= w[1].end && w[0] != w[1]);
		}
	}

	#[test]
	fn sticky_scroll_scopes_and_hierarchical_outline() {
		let src = "\
mod engine {
    pub struct Worker {
        id: usize,
    }

    impl Worker {
        pub fn execute(&self) {
            let v = self.id + 1;
            println!(\"{v}\");
        }
    }
}
";
		let tree = parse_str(Lang::Rust, src).unwrap().unwrap();
		let scopes = enclosing_scopes(&tree, &src, 8);
		let displays: Vec<&str> = scopes.iter().map(|s| s.display.as_str()).collect();
		assert_eq!(displays, ["mod engine", "impl Worker", "fn execute"]);
		assert_eq!(scopes[0].line, 0);
		assert_eq!(scopes[1].line, 5);
		assert_eq!(scopes[2].line, 6);

		let syms = outline(&tree, &src, Lang::Rust);
		assert_eq!(syms.len(), 1);
		assert_eq!(syms[0].name, "engine");
		assert_eq!(syms[0].kind, SymbolKind::Module);
		assert_eq!(syms[0].children.len(), 2);
		assert_eq!(syms[0].children[0].name, "Worker");
		assert_eq!(syms[0].children[0].kind, SymbolKind::Struct);
		assert_eq!(syms[0].children[1].name, "Worker");
		assert_eq!(syms[0].children[1].kind, SymbolKind::Impl);
		assert_eq!(syms[0].children[1].children.len(), 1);
		assert_eq!(syms[0].children[1].children[0].name, "execute");
		assert_eq!(syms[0].children[1].children[0].kind, SymbolKind::Method);
	}

	#[test]
	fn outline_keeps_wrapped_declarations_and_member_order() {
		let exported = "export class Box {\n  constructor() {}\n  value() {}\n}";
		let src = format!("{exported}\nexport {{ Object as Renamed }};\nfunction after() {{}}\n");
		let tree = parse_str(Lang::JavaScript, &src).unwrap().unwrap();
		assert!(!tree.root_node().has_error());
		let symbols = outline(&tree, &src, Lang::JavaScript);
		let flat: Vec<_> = flatten(&symbols)
			.into_iter()
			.map(|(depth, symbol)| (depth, symbol.kind, symbol.name.as_str(), symbol.start_line))
			.collect();
		assert_eq!(flat, [
			(0, SymbolKind::Class, "Box", 0),
			(1, SymbolKind::Constructor, "constructor", 1),
			(1, SymbolKind::Method, "value", 2),
			(0, SymbolKind::Function, "after", 5),
		]);
		assert_eq!(&src[symbols[0].full_range.clone()], exported);
		assert_eq!(&src[symbols[0].selection_range.clone()], "Box");
	}

	#[test]
	fn deeply_nested_rust_outline_keeps_inner_and_top_level_symbols() {
		stencil_thread::Builder::new("deep-outline", stencil_thread::Qos::Utility)
			.stack_size(256 * 1024)
			.spawn(|| {
				const DEPTH: usize = 20_000;
				let src = format!(
					"{}fn inner() {{}}\n{}fn after() {{}}\n",
					"mod m {\n".repeat(DEPTH),
					"}\n".repeat(DEPTH)
				);
				let tree = parse_str(Lang::Rust, &src).unwrap().unwrap();
				assert!(!tree.root_node().has_error());
				let symbols = outline(&tree, &src, Lang::Rust);
				let copy = symbols.clone();
				for roots in [symbols, copy] {
					assert_eq!(roots.len(), 2);
					assert_eq!(roots[1].name, "after");
					let flat = flatten(&roots);
					assert_eq!(flat.len(), DEPTH + 2);
					for (expected, &(depth, symbol)) in flat[..DEPTH].iter().enumerate() {
						assert_eq!(depth, expected);
						assert_eq!(symbol.kind, SymbolKind::Module);
						assert_eq!(symbol.name, "m");
					}
					let (depth, inner) = flat[DEPTH];
					assert_eq!((depth, inner.name.as_str(), inner.start_line), (DEPTH, "inner", DEPTH));
					let (depth, after) = flat[DEPTH + 1];
					assert_eq!(
						(depth, after.name.as_str(), after.start_line),
						(0, "after", DEPTH * 2 + 1)
					);
					drop(roots);
				}
			})
			.unwrap()
			.join()
			.unwrap();
	}

	#[test]
	fn runnable_detection_across_rust_ts_python_and_go() {
		let rust_src = "\
fn main() {}

#[cfg(test)]
mod tests {
    #[test]
    fn adds_numbers() {}

    #[tokio::test]
    async fn fetches_data() {}
}
";
		let tree = parse_str(Lang::Rust, rust_src).unwrap().unwrap();
		let rs = runnables(&tree, &rust_src, Lang::Rust, Some(Path::new("src/main.rs")));
		assert_eq!(rs.len(), 4, "rust runnables: {rs:?}");
		assert_eq!(rs[0].kind, RunnableKind::Main);
		assert_eq!(rs[0].command, "cargo run");
		assert_eq!(rs[1].kind, RunnableKind::Suite);
		assert_eq!(rs[1].command, "cargo test tests");
		assert_eq!(rs[2].kind, RunnableKind::Test);
		assert_eq!(rs[2].command, "cargo test tests::adds_numbers -- --exact --nocapture");
		assert_eq!(rs[3].kind, RunnableKind::Test);
		assert_eq!(rs[3].command, "cargo test tests::fetches_data -- --exact --nocapture");

		let ts_src = "\
describe('math', () => {
    it('adds', () => {});
    test('subtracts', () => {});
});
";
		let tree = parse_str(Lang::TypeScript, ts_src).unwrap().unwrap();
		let ts = runnables(&tree, &ts_src, Lang::TypeScript, Some(Path::new("math.test.ts")));
		assert_eq!(ts.len(), 3, "ts runnables: {ts:?}");
		assert_eq!(ts[0].kind, RunnableKind::Suite);
		assert!(ts[0].command.contains("bun test math.test.ts -t math"));
		assert_eq!(ts[1].kind, RunnableKind::Test);
		assert!(ts[1].command.contains("-t adds"));

		let py_src = "\
class TestCalc:
    def test_add(self):
        assert 1 + 1 == 2

if __name__ == \"__main__\":
    print(\"hi\")
";
		let tree = parse_str(Lang::Python, py_src).unwrap().unwrap();
		let py = runnables(&tree, &py_src, Lang::Python, Some(Path::new("test_calc.py")));
		assert_eq!(py.len(), 3, "python runnables: {py:?}");
		assert_eq!(py[0].kind, RunnableKind::Suite);
		assert_eq!(py[1].kind, RunnableKind::Test);
		assert!(py[1].command.contains("pytest test_calc.py -k test_add"));
		assert_eq!(py[2].kind, RunnableKind::Main);
		assert!(py[2].command.contains("python3 test_calc.py"));

		let go_src = "\
package calc

import \"testing\"

func TestAdd(t *testing.T) {}

func BenchmarkAdd(b *testing.B) {}

func main() {}
";
		let tree = parse_str(Lang::Go, go_src).unwrap().unwrap();
		let go = runnables(&tree, &go_src, Lang::Go, Some(Path::new("calc_test.go")));
		assert_eq!(go.len(), 3, "go runnables: {go:?}");
		assert_eq!(go[0].command, "go test -v -run '^TestAdd$' .");
		assert_eq!(go[1].command, "go test -v -run '^$' -bench '^BenchmarkAdd$' .");
		assert_eq!(go[2].command, "go run .");
	}

	#[test]
	fn nested_js_tests_are_found_in_order() {
		let src = "\
import { describe, it } from 'bun:test';
class Suite { run() { it('in a method', () => {}); } }
describe('outer', () => {
	const cases = [1, 2].map(n => n + 1);
	it.only(\"it's quoted\", () => {
		expect(1).toBe(1);
	});
	describe.only('inner', () => {
		test.concurrent(`template`, async () => {});
		if (cases) { test('in a branch', () => {}); }
		it('first on its line', () => {}); it('second', () => {});
	});
	it(name, () => {});
	it('', () => {});
	suite.it('not ours', () => {});
	it('last', () => {}).timeout(5);
});
test('after', () => {});
";
		for lang in [Lang::JavaScript, Lang::TypeScript, Lang::Tsx] {
			let tree = parse_str(lang, src).unwrap().unwrap();
			let found = runnables(&tree, &src, lang, Some(Path::new("a/b.test.js")));
			// Which of two calls on a line has its button is not said.
			let shared: Vec<_> = found.iter().filter(|r| r.line == 10).collect();
			assert_eq!(shared.len(), 1, "{lang:?}: one button for the shared line");
			let targets: Vec<_> = found
				.iter()
				.filter(|r| r.line != 10)
				.map(|r| (r.kind, r.line, r.symbol.as_str()))
				.collect();
			let (test, suite) = (RunnableKind::Test, RunnableKind::Suite);
			assert_eq!(
				targets,
				[
					(test, 1, "in a method"),
					(suite, 2, "outer"),
					(test, 4, "it's quoted"),
					(suite, 7, "inner"),
					(test, 8, "template"),
					(test, 9, "in a branch"),
					(test, 15, "last"),
					(test, 17, "after"),
				],
				"{lang:?}"
			);
			assert_eq!(found[2].label, "Run test it's quoted");
			assert_eq!(found[2].command, r"bun test b.test.js -t 'it'\''s quoted'");
			assert_eq!(found[3].label, "Run suite inner");
			assert_eq!(found[3].command, "bun test b.test.js -t inner");
		}
	}

	#[test]
	fn deeply_nested_code_keeps_its_runnables_folds_and_scopes() {
		// Each call or `+` nests the ones before it, so what the first holds
		// sits deepest.
		const N: usize = 50_000;
		let deepest = "class Deepest {\n\trun() {\n\t\tit('deepest', () => {});\n\t}\n}";
		let calls = format!("start({deepest}){};\nit('after', () => {{}});\n", "\n.a()".repeat(N));
		let sum = format!("x = {deepest}{};\nit('after', () => {{}});\n", " +\n'line'".repeat(N));
		for src in [&calls, &sum] {
			let tree = parse_str(Lang::JavaScript, src).unwrap().unwrap();
			assert!(!tree.root_node().has_error());
			let found = runnables(&tree, src, Lang::JavaScript, None);
			let found: Vec<_> = found.iter().map(|r| (r.line, r.symbol.as_str())).collect();
			assert_eq!(found, [(2, "deepest"), (5 + N, "after")]);
			let folds = folds(&tree, src);
			assert!(folds.iter().any(|f| (f.start_line, f.end_line) == (0, 4)), "{folds:?}");
			let scopes = enclosing_scopes(&tree, src, 2);
			let scopes: Vec<_> = scopes.iter().map(|s| s.display.as_str()).collect();
			assert_eq!(scopes, ["class Deepest", "fn run"]);
		}

		let mods = format!(
			"{}#[test]\nfn deepest() {{}}\n{}#[test]\nfn after() {{}}\n",
			"mod m {\n".repeat(N),
			"}\n".repeat(N)
		);
		let tree = parse_str(Lang::Rust, &mods).unwrap().unwrap();
		let found = runnables(&tree, &mods, Lang::Rust, None);
		assert_eq!(found.len(), 2);
		assert_eq!(found[0].line, N + 1);
		assert_eq!(found[0].symbol, format!("{}deepest", "m::".repeat(N)));
		assert_eq!(found[1].command, "cargo test after -- --exact --nocapture");
	}

	#[test]
	fn rust_attributes_reach_only_the_item_under_them() {
		let src = "\
#[test]
// a comment between
/* and another */
#[ignore]
fn tested() {}
fn plain() {}
#[test]
struct Between;
fn after_a_struct() {}
#[cfg(test)]
mod checks {
	#[bench]
	fn timed() {}
	#[test]
}
fn after_a_module() {}
#[cfg(test)]
mod elsewhere;
mod tests {}
fn main() {}
";
		let tree = parse_str(Lang::Rust, src).unwrap().unwrap();
		let found = runnables(&tree, &src, Lang::Rust, None);
		let commands: Vec<_> = found.iter().map(|r| (r.line, r.command.as_str())).collect();
		assert_eq!(commands, [
			(4, "cargo test tested -- --exact --nocapture"),
			(10, "cargo test checks"),
			(12, "cargo bench checks::timed"),
			(18, "cargo test tests"),
			(19, "cargo run"),
		]);
	}

	#[test]
	fn wasm_grammar_manifest_and_sha_verification() {
		assert_eq!(wasm_grammars::RELEASE, "v1");
		assert!(!wasm_grammars::ALL.is_empty());
		for g in wasm_grammars::ALL {
			assert_eq!(g.sha256.len(), 64, "valid sha256 hex for {}", g.language);
			assert!(g.size > 0);
			let url = g.asset_url(None);
			assert!(url.starts_with(DEFAULT_GRAMMARS_URL));
			assert!(url.ends_with(".wasm.zst"));
		}

		// Build a synthetic WasmGrammar and verify both valid and tampered
		// payloads.
		let payload = b"\0asm\x01\0\0\0test-wasm-bytes";
		let digest = {
			use sha2::{Digest, Sha256};
			stencil_encoding::hex::encode(&Sha256::digest(payload))
		};
		let digest_static: &'static str = Box::leak(digest.into_boxed_str());
		let good = WasmGrammar::new("test", "test", "test.wasm", digest_static, payload.len() as u64);
		assert!(verify_wasm_bytes(&good, payload).is_ok());

		// Wrong size fails.
		assert!(matches!(verify_wasm_bytes(&good, b"short"), Err(GrammarError::Integrity { .. })));

		// Tampered byte of same length fails SHA-256 check.
		let mut bad = payload.to_vec();
		bad[8] ^= 0xff;
		assert!(matches!(verify_wasm_bytes(&good, &bad), Err(GrammarError::Integrity { .. })));
	}

	#[test]
	fn cpp_module_file_parses_ordinary_declarations_with_cpp_grammar() {
		let lang = Lang::from_path(Path::new("src/math.cppm")).expect("cpp module lang");
		assert_eq!(lang, Lang::Cpp);
		let src = "\
export module math:part;
import :helpers;

struct Counter {
    int value;
    int next() {
        return ++value;
    }
};

int add(int a, int b) {
    return a + b;
}
";
		let tree = parse_str(lang, src).unwrap().unwrap();
		let names: Vec<String> = flatten(&outline(&tree, &src, lang))
			.into_iter()
			.map(|(_, sym)| sym.name.clone())
			.collect();
		assert!(names.iter().any(|n| n == "Counter"), "outline names: {names:?}");
		assert!(names.iter().any(|n| n == "add"), "outline names: {names:?}");
	}
}
