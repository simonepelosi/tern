use std::fs;

use syntect::parsing::{SyntaxDefinition, SyntaxSet};

/// Bat's grammars are already linked by index. Append ours so they win
/// name and extension lookups without changing bat's internal links.
pub(crate) fn build() -> SyntaxSet {
	let mut files: Vec<_> = fs::read_dir("src/syntaxes")
		.expect("the vendored syntaxes")
		.map(|entry| entry.expect("a directory entry").path())
		.filter(|path| path.extension().is_some_and(|ext| ext == "sublime-syntax"))
		.collect();
	files.sort_unstable();
	let mut builder = two_face::syntax::extra_newlines().into_builder();
	for path in files {
		let src = fs::read_to_string(&path).expect("a readable syntax");
		// CMakeCommands is included by scope and has no `name:` of its own.
		let name = path.file_stem().and_then(|stem| stem.to_str());
		let def = SyntaxDefinition::load_from_str(&src, true, name)
			.unwrap_or_else(|e| panic!("{}: {e}", path.display()));
		builder.add(def);
	}
	builder.build()
}
