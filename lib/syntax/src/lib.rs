//! Bat's curated grammars and Stencil's native overrides, with the matching
//! syntect parser. Lines passed to the parser must retain their endings.

pub use syntect::{parsing, util::LinesWithEndings};

/// Loads a fresh grammar set. Reuse it across parses to share lazily
/// compiled regexes. Native callers can extend it with `into_builder()`.
pub fn load() -> parsing::SyntaxSet {
	#[cfg(not(target_family = "wasm"))]
	{
		syntect::dumps::from_uncompressed_data(include_bytes!(concat!(
			env!("OUT_DIR"),
			"/syntaxes.packdump"
		)))
		.expect("the grammar dump build.rs wrote")
	}
	// The Oniguruma pack would deserialize but fail on unsupported patterns
	// at first use. Use the pack two-face validates against fancy-regex.
	#[cfg(target_family = "wasm")]
	{
		two_face::syntax::extra_newlines()
	}
}

#[cfg(all(test, not(target_family = "wasm")))]
mod builder;

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn grammar_dump_preserves_linked_definitions() {
	let expected = builder::build().into_builder();
	let actual = load().into_builder();
	assert_eq!(actual.syntaxes().len(), expected.syntaxes().len());
	for (loaded, source) in actual.syntaxes().iter().zip(expected.syntaxes()) {
		assert_eq!(loaded, source, "grammar changed: {}", source.name);
	}
}
