//! The syntect engine: grammars, scope-to-[`Token`] folding and the
//! stateful [`HighlightStream`].
//!
//! The grammar set is live on native: [`user_syntaxes`] swaps in one rebuilt
//! with other user grammars and bumps [`generation`]. What is made from a set
//! holds it (an `Arc`): a [`Lang`], and every parser state ([`Parser`], inside
//! a [`HighlightStream`], a tracker or a [`super::Checkpoint`]), which only
//! ever lexes with the set it started on, since syntect states index their
//! set's contexts. A set is freed once nothing holds it. The browser has one
//! set, behind the same types.

use std::{
	cell::RefCell,
	ops::Range,
	sync::{Arc, LazyLock},
};
#[cfg(native)]
use std::{
	path::PathBuf,
	sync::atomic::{AtomicU64, Ordering},
};

#[cfg(native)]
use parking_lot::{Mutex, RwLock};
use stencil_hash::HashMap;
#[cfg(native)]
use stencil_syntax::parsing::SyntaxDefinition;
use stencil_syntax::{
	LinesWithEndings,
	parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet},
};
#[cfg(native)]
use stencil_thread::Qos;

use super::{
	isa::Isa,
	token::{Spans, Token},
};

/// A grammar set and the swap that made it current.
pub struct Grammars {
	/// The grammars, the user's ([`user_languages`]) after the built-in ones.
	set:        SyntaxSet,
	/// How many of them are built in.
	builtin:    usize,
	/// The [`generation`] it was swapped in at (0: the set at launch).
	#[cfg(native)]
	generation: u64,
}

impl Grammars {
	/// The [`generation`] it was swapped in at.
	#[cfg(native)]
	pub(super) const fn generation(&self) -> u64 {
		self.generation
	}
}

/// A resolved grammar: one grammar of one set. The same grammar of a set
/// swapped in later is another `Lang` (they compare unequal).
#[derive(Clone)]
pub struct Lang {
	/// The set it belongs to (kept alive by it).
	set:   Arc<Grammars>,
	/// Its index in the set's grammars.
	index: usize,
}

impl Lang {
	/// The grammar `syntax` of `set` (a reference into its grammars).
	fn of(set: &Arc<Grammars>, syntax: &SyntaxReference) -> Self {
		let syntaxes = set.set.syntaxes();
		let index = (std::ptr::from_ref(syntax).addr() - syntaxes.as_ptr().addr())
			/ size_of::<SyntaxReference>();
		debug_assert!(std::ptr::eq(&syntaxes[index], syntax), "a grammar of the set");
		Self { set: Arc::clone(set), index }
	}

	/// Its syntect grammar.
	fn syntax(&self) -> &SyntaxReference {
		&self.set.set.syntaxes()[self.index]
	}

	/// The grammar's name (`Rust`, `TypeScriptReact`, …).
	pub fn name(&self) -> &str {
		&self.syntax().name
	}

	/// A fresh parser state for this grammar (the start of a text).
	pub(super) fn fresh(&self) -> Parser {
		Parser {
			lang:  self.clone(),
			parse: ParseState::new(self.syntax()),
			stack: ScopeStack::new(),
		}
	}

	/// The [`generation`] of its set.
	#[cfg(native)]
	pub(super) fn generation(&self) -> u64 {
		self.set.generation
	}
}

impl std::fmt::Debug for Lang {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_tuple("Lang").field(&self.syntax().name).finish()
	}
}

impl PartialEq for Lang {
	fn eq(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.set, &other.set) && self.index == other.index
	}
}

impl Eq for Lang {}

/// Parser state over a text: syntect's parse state and scope stack, and the
/// set whose contexts the state indexes (the only set it lexes with).
#[derive(Clone)]
pub struct Parser {
	/// The grammar it lexes with.
	lang:  Lang,
	/// syntect's parser state.
	parse: ParseState,
	/// The scopes open at this point.
	stack: ScopeStack,
}

impl Parser {
	/// Parses `line` (with its line break), advancing the state, and hands
	/// `emit` each categorized run (see [`scan_line`]); whether it parsed.
	pub(super) fn scan(
		&mut self,
		line: &str,
		emit: Option<&mut dyn FnMut(Token, Range<usize>)>,
	) -> bool {
		scan_line(line, &self.lang, &mut self.parse, &mut self.stack, emit)
	}

	/// Parses `line` (with its line break), advancing the state, and returns
	/// its spans and whether it parsed.
	fn highlight(&mut self, line: &str) -> (Spans, bool) {
		let mut spans: Spans = Vec::new();
		let parsed = self.scan(line, Some(&mut |token, range| push_merged(&mut spans, token, range)));
		(spans, parsed)
	}

	/// The set it lexes with.
	pub(super) const fn grammars(&self) -> &Arc<Grammars> {
		&self.lang.set
	}

	/// The scopes open at this point.
	#[cfg(all(test, native))]
	pub(super) const fn stack(&self) -> &ScopeStack {
		&self.stack
	}
}

/// Equal states of the same set: lexing on from either gives the same spans.
impl PartialEq for Parser {
	fn eq(&self, other: &Self) -> bool {
		self.lang == other.lang && self.parse == other.parse && self.stack == other.stack
	}
}

impl Eq for Parser {}

/// Where the user grammars come from, and what the current set holds of
/// them.
#[cfg(native)]
struct Sources {
	/// The sources the first use loads (recorded until then).
	pending: Vec<PathBuf>,
	/// Once loaded: the grammar files the current set was built from, in
	/// load order, each with a hash of its contents (`None`: unreadable).
	loaded:  Option<Vec<(PathBuf, Option<u64>)>>,
}

/// The user grammar sources; locked through every load, so loads serialize.
#[cfg(native)]
static SOURCES: Mutex<Sources> = Mutex::new(Sources { pending: Vec::new(), loaded: None });

/// Swaps [`user_syntaxes`] made.
#[cfg(native)]
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// The current grammars: `stencil-syntax`'s precompiled set plus the user's
/// ([`user_syntaxes`]); replaced by every swap.
#[cfg(native)]
static CURRENT: LazyLock<RwLock<Arc<Grammars>>> = LazyLock::new(|| {
	let mut sources = SOURCES.lock();
	let files = read_grammar_files(&std::mem::take(&mut sources.pending));
	let grammars = build(&files, 0);
	sources.loaded = Some(fingerprint(&files));
	RwLock::new(Arc::new(grammars))
});

#[cfg(wasm)]
static CURRENT: LazyLock<Arc<Grammars>> = LazyLock::new(|| {
	let set = stencil_syntax::load();
	let builtin = set.syntaxes().len();
	Arc::new(Grammars { set, builtin })
});

/// The current grammars.
pub fn current() -> Arc<Grammars> {
	#[cfg(native)]
	{
		Arc::clone(&CURRENT.read())
	}
	#[cfg(wasm)]
	{
		Arc::clone(&CURRENT)
	}
}

/// How many times [`user_syntaxes`] swapped the grammar set in (0 at
/// launch). Any thread.
#[cfg(native)]
pub fn generation() -> u64 {
	GENERATION.load(Ordering::Acquire)
}

/// Sets where the grammars beyond the built-in ones come from;
/// whether that swapped a new grammar set in.
///
/// Sources are `.sublime-syntax` files and folders of them (a folder's
/// `*.sublime-syntax` files load in file name order), lowest priority
/// first: a later grammar wins a name or extension an earlier one or a
/// built-in one has (name a grammar `Rust` or list `rs` and it highlights
/// Rust).
///
/// Before the grammar set is first used it only records `sources` (the
/// first use loads them) and returns `false`. After, it reads them and,
/// when the grammars differ from the loaded ones (any file's contents, the
/// files, their order), builds the built-in ones plus them, swaps the new
/// set in, bumps [`generation`], warms the new set's common grammars on the
/// user pool (as [`warm`] does) and returns `true`; the same grammars return
/// `false` and rebuild nothing. Highlighting started before a swap goes on
/// with the set it started on; [`super::refresh`] moves the live views to
/// the new one.
///
/// Blocks for the read and build (about 0.1–0.5 s): never call it on a UI
/// thread once highlighting started. Concurrent calls serialize. A missing
/// source adds nothing; a grammar that does not load is skipped with a
/// warning naming the file, the rest still load. Grammars use syntect's
/// [Sublime syntax](https://www.sublimetext.com/docs/syntax.html) format;
/// their scopes fold into [`Token`]s as the built-in ones' do.
#[cfg(native)]
pub fn user_syntaxes(sources: Vec<PathBuf>) -> bool {
	let mut state = SOURCES.lock();
	let Some(loaded) = &state.loaded else {
		state.pending = sources;
		return false;
	};
	let files = read_grammar_files(&sources);
	let fingerprint = fingerprint(&files);
	if *loaded == fingerprint {
		return false;
	}
	// Only a swap moves the generation, and swaps serialize on `state`.
	let grammars = Arc::new(build(&files, generation() + 1));
	let old = {
		let mut current = CURRENT.write();
		let old = std::mem::replace(&mut *current, Arc::clone(&grammars));
		GENERATION.store(grammars.generation, Ordering::Release);
		old
	};
	state.loaded = Some(fingerprint);
	drop(state);
	tracing::info!(generation = grammars.generation, "grammar set swapped in");
	// Freed here when nothing else holds it, outside the locks.
	drop(old);
	warm_grammars(&grammars);
	true
}

/// The built-in grammars plus those of `files`, in order, as the set of
/// `generation`: a later one wins a name or extension an earlier one or a
/// built-in one has. A file that does not parse (a regex that does not compile
/// included) is skipped with a warning.
#[cfg(native)]
fn build(files: &[(PathBuf, Option<String>)], generation: u64) -> Grammars {
	let _span = tracing::debug_span!("load_syntaxes").entered();
	let started = std::time::Instant::now();
	let set = stencil_syntax::load();
	let builtin = set.syntaxes().len();
	let defs: Vec<SyntaxDefinition> = files
		.iter()
		.filter_map(|(path, src)| {
			let src = src.as_deref()?;
			let stem = path.file_stem().and_then(|s| s.to_str());
			SyntaxDefinition::load_from_str(src, true, stem)
				.inspect_err(|error| {
					tracing::warn!(file = %path.display(), %error, "user grammar skipped");
				})
				.ok()
		})
		.collect();
	let set = if defs.is_empty() {
		set
	} else {
		let mut builder = set.into_builder();
		for def in defs {
			builder.add(def);
		}
		builder.build()
	};
	tracing::info!(
		grammars = set.syntaxes().len(),
		elapsed = ?started.elapsed(),
		"grammar set loaded"
	);
	Grammars { set, builtin, generation }
}

/// The grammar files of `sources` in load order, with their contents
/// (`None`: unreadable, with a warning): a file as is, a folder's
/// `*.sublime-syntax` files in file name order. A missing source adds
/// nothing.
#[cfg(native)]
fn read_grammar_files(sources: &[PathBuf]) -> Vec<(PathBuf, Option<String>)> {
	let mut files = Vec::new();
	for source in sources {
		match std::fs::read_dir(source) {
			Ok(entries) => {
				let mut found: Vec<PathBuf> = entries
					.flatten()
					.map(|entry| entry.path())
					.filter(|path| path.extension().is_some_and(|ext| ext == "sublime-syntax"))
					.collect();
				found.sort();
				files.extend(found);
			},
			Err(_) if source.is_file() => files.push(source.clone()),
			Err(_) => {},
		}
	}
	files
		.into_iter()
		.filter_map(|path| match std::fs::read_to_string(&path) {
			Ok(src) => Some((path, Some(src))),
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
			Err(error) => {
				tracing::warn!(file = %path.display(), %error, "user grammar unreadable");
				Some((path, None))
			},
		})
		.collect()
}

/// What tells `files` apart from other grammar files: their paths, order
/// and contents.
#[cfg(native)]
fn fingerprint(files: &[(PathBuf, Option<String>)]) -> Vec<(PathBuf, Option<u64>)> {
	files
		.iter()
		.map(|(path, src)| (path.clone(), src.as_deref().map(stencil_hash::hash)))
		.collect()
}

/// Language aliases: (names and extensions, syntax name), checked before the
/// grammars' own names and extensions: kit's pick where grammars claim the
/// same extension (`fs`, `asm`) and the code-block names of grammars named
/// otherwise (`fsharp`, `gdscript`).
const LANG_ALIASES: &[(&[&str], &str)] = &[
	(&["ts", "mts", "cts", "typescript"], "TypeScript"),
	(&["tsx"], "TypeScriptReact"),
	// bat's set keeps syntect's old `JavaScript` beside `JavaScript (Babel)`;
	// the old one never returns on deeply nested code.
	(&["js", "jsx", "javascript", "mjs", "cjs"], "JavaScript (Babel)"),
	(&["py", "python"], "Python"),
	(&["rb", "ruby"], "Ruby"),
	(&["jl", "julia"], "Julia"),
	(&["nix"], "Nix"),
	(&["mermaid", "mmd"], "Mermaid"),
	(&["tla", "tlaplus", "tla+"], "TLA+"),
	(&["rs", "rust"], "Rust"),
	(&["go", "golang"], "Go"),
	(&["java"], "Java"),
	(&["kt", "kts", "kotlin"], "Kotlin"),
	(&["swift"], "Swift"),
	(&["c"], "C"),
	(&["cpp", "cc", "cxx", "c++", "hpp", "hxx", "hh"], "C++"),
	(&["cs", "csharp"], "C#"),
	(&["wgsl"], "WGSL"),
	(&["hlsl", "hlsli"], "HLSL"),
	(&["metal", "msl"], "Metal"),
	(&["cu", "cuh", "cuda"], "CUDA"),
	(&["ptx"], "PTX"),
	(&["php"], "PHP"),
	(&["sh", "bash", "zsh", "shell"], "Bash"),
	(&["ps1", "powershell"], "PowerShell"),
	(&["html", "htm"], "HTML"),
	(&["vue"], "Vue Component"),
	(&["svelte"], "Svelte"),
	(&["astro"], "Astro"),
	(&["css"], "CSS"),
	(&["scss"], "SCSS"),
	(&["sass"], "Sass"),
	(&["less"], "Less"),
	(&["json"], "JSON"),
	(&["yaml", "yml"], "YAML"),
	(&["toml"], "TOML"),
	(&["xml"], "XML"),
	(&["md", "markdown"], "Markdown"),
	// TikZ is TeX: LaTeX's grammar reads it.
	(&["tikz"], "LaTeX"),
	(&["sql"], "SQL"),
	// Luau (Roblox, app plugins) is Lua plus types: Lua's grammar reads it.
	(&["lua", "luau"], "Lua"),
	(&["r"], "R"),
	(&["scala"], "Scala"),
	(&["clj", "clojure"], "Clojure"),
	(&["el", "elisp", "emacs-lisp", "emacslisp"], "Lisp"),
	(&["ex", "exs", "elixir"], "Elixir"),
	(&["erl", "erlang"], "Erlang"),
	(&["hs", "haskell"], "Haskell"),
	(&["ml", "ocaml"], "OCaml"),
	(&["vim"], "VimL"),
	(&["graphql", "gql"], "GraphQL"),
	(&["proto", "protobuf"], "Protocol Buffer"),
	(&["tf", "hcl", "terraform"], "Terraform"),
	(&["dockerfile", "docker", "containerfile"], "Dockerfile"),
	(&["makefile", "make", "just", "justfile"], "Makefile"),
	(&["cmake", "cmakelists"], "CMake"),
	(&["ini", "cfg", "conf", "config"], "INI"),
	(&["diff", "patch"], "Diff"),
	(&["gitignore"], "Git Ignore"),
	(&["gitattributes"], "Git Attributes"),
	// GLSL claims `.fs` too, for fragment shaders that mostly say `.frag`.
	(&["fs", "fsharp"], "F#"),
	(&["fortran"], "Fortran (Modern)"),
	(&["gdscript", "godot"], "GDScript (Godot Engine)"),
	(&["apache", "apacheconf"], "Apache Conf"),
	(&["ll", "llvm", "llvm-ir"], "LLVM IR"),
	(&["x86asm", "x86", "x86_64", "x86-64", "x64", "amd64", "nasm", "masm", "yasm"], "x86 Assembly"),
	(&["arm64", "aarch64"], "ARM64 Assembly"),
	// Assembly that names no instruction set reads as this machine's (`s`
	// stays R's, whose grammar claims it; `.s` files resolve in [`language`]).
	(&["asm", "assembly", "gas"], assembly(Isa::HOST)),
];

/// The grammar of `isa`'s assembly.
const fn assembly(isa: Isa) -> &'static str {
	match isa {
		Isa::X86 => "x86 Assembly",
		Isa::Arm64 => "ARM64 Assembly",
	}
}

/// The syntax name `lang` aliases (case-insensitive).
fn find_alias(lang: &str) -> Option<&'static str> {
	LANG_ALIASES
		.iter()
		.find(|(aliases, _)| aliases.iter().any(|a| lang.eq_ignore_ascii_case(a)))
		.map(|(_, target)| *target)
}

/// The grammar of a language token: an alias, else a file extension or a
/// syntax name (the last grammar that claims it), falling back to `C++` for
/// extensions classified as [`stencil_filetype::FileType::Cpp`].
fn find_syntax<'a>(ss: &'a SyntaxSet, lang: &str) -> Option<&'a SyntaxReference> {
	if lang.is_empty() {
		return None;
	}
	match find_alias(lang) {
		Some(alias) => ss
			.find_syntax_by_name(alias)
			.or_else(|| ss.find_syntax_by_token(alias)),
		None => ss.find_syntax_by_token(lang).or_else(|| {
			(stencil_filetype::FileType::from_extension(lang) == Some(stencil_filetype::FileType::Cpp))
				.then(|| ss.find_syntax_by_name("C++"))
				.flatten()
		}),
	}
}

/// The grammar of a language name, token or extension (`rust`, `tsx`,
/// `Makefile`), in the current set.
pub fn lookup(lang: &str) -> Option<Lang> {
	lookup_in(&current(), lang)
}

/// [`lookup`] in `set`.
pub fn lookup_in(set: &Arc<Grammars>, lang: &str) -> Option<Lang> {
	find_syntax(&set.set, lang).map(|syntax| Lang::of(set, syntax))
}

/// The languages of the user's grammars ([`user_syntaxes`]) in the current
/// set, as a code block names them, in load order (none in the browser).
///
/// Each is a lowercase word [`lookup`] resolves to that grammar: its name,
/// else the first of its extensions that does. A hidden grammar, or one no
/// word reaches (a later grammar or an alias takes them all), is left out.
pub fn user_languages() -> Vec<String> {
	user_languages_in(&current())
}

/// [`user_languages`] of `grammars`.
fn user_languages_in(grammars: &Grammars) -> Vec<String> {
	let set = &grammars.set;
	set.syntaxes()[grammars.builtin..]
		.iter()
		.filter(|syntax| !syntax.hidden)
		.filter_map(|syntax| {
			std::iter::once(&syntax.name)
				.chain(&syntax.file_extensions)
				.filter(|word| !word.contains(char::is_whitespace))
				.find(|word| find_syntax(set, word).is_some_and(|found| std::ptr::eq(found, syntax)))
				.map(|word| word.to_ascii_lowercase())
		})
		.collect()
}

/// The grammar for a file path.
///
/// Special file names (`Dockerfile*`, `Containerfile`, `justfile`,
/// `CMakeLists.txt`, `Makefile`, `.emacs`), assembly (`.s`, `.S`, `.asm`:
/// the instruction set a word of the path names, else this machine's for
/// `.s` and x86, NASM's and MASM's, for `.asm`), the whole file name where a
/// grammar lists it (`requirements.txt`, `nginx.conf`, `go.mod`), then the
/// longest compound extension a grammar lists (`blade.php` before `php` in
/// `view.blade.php`), else the extension (for a dotfile, its name after the
/// dot). Resolved in the current set.
pub fn language(path: &str) -> Option<Lang> {
	language_in(&current(), path)
}

/// [`language`] in `set`.
pub fn language_in(set: &Arc<Grammars>, path: &str) -> Option<Lang> {
	let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
	let lower = base.to_ascii_lowercase();
	let ext = lower.rsplit_once('.').map(|(_, ext)| ext);
	let special = match lower.as_str() {
		"containerfile" => Some("dockerfile"),
		"justfile" => Some("just"),
		"cmakelists.txt" => Some("cmake"),
		"makefile" | "gnumakefile" => Some("makefile"),
		".emacs" => Some("emacs-lisp"),
		name if name == "dockerfile" || name.starts_with("dockerfile.") => Some("dockerfile"),
		_ if ext == Some("s") => Some(assembly(Isa::named(path).unwrap_or(Isa::HOST))),
		_ if ext == Some("asm") => Some(assembly(Isa::named(path).unwrap_or(Isa::X86))),
		_ => None,
	};
	if let Some(lang) = special {
		return lookup_in(set, lang);
	}
	let compound = base
		.match_indices('.')
		.map(|(at, _)| &base[at + 1..])
		.filter(|suffix| suffix.contains('.'));
	std::iter::once(base)
		.chain(compound)
		.find_map(|name| set.set.find_syntax_by_extension(name))
		.map(|syntax| Lang::of(set, syntax))
		.or_else(|| ext.and_then(|ext| lookup_in(set, ext)))
}

/// Scopes each category starts with, checked in order: the first category
/// with a prefix of a scope wins, so narrower prefixes come before the
/// broader ones they share a start with.
const SCOPE_TOKENS: &[(&[&str], Token)] = &[
	(&["comment.block.documentation", "comment.line.documentation"], Token::DocComment),
	(&["comment"], Token::Comment),
	(&["markup.inserted"], Token::Inserted),
	(&["markup.deleted"], Token::Deleted),
	(&["meta.diff.header", "meta.diff.range"], Token::Keyword),
	// Before `entity.name` (a Markdown heading's text) and `punctuation`.
	(
		&["markup.heading", "entity.name.section.markdown", "punctuation.definition.heading"],
		Token::Heading,
	),
	// Before `string` (`string.other.link`); a link's text has no scope of
	// its own inside `meta.link`.
	(&["markup.underline.link", "meta.link", "meta.image", "string.other.link"], Token::Link),
	// Before `string`, `constant.character` and `constant.other`.
	(
		&[
			"constant.character.escape",
			"constant.character.entity",
			"constant.other.placeholder",
			"constant.other.format-spec",
		],
		Token::Escape,
	),
	// Inline code reads as a literal. Not `meta.string`: it spans a whole
	// string, interpolations included, and grammars clear only `string.*`
	// inside `{x}`, `#{x}` or `$(x)`.
	(&["string", "constant.character", "markup.raw.inline"], Token::String),
	(&["constant.numeric", "constant.integer"], Token::Number),
	// Before `storage.modifier` (shader attributes) and `variable` (an
	// attribute's or decorator's name; its `#`/`@` stays punctuation).
	(
		&["support.macro", "entity.name.macro", "variable.annotation", "storage.modifier.attribute"],
		Token::Macro,
	),
	// Before `keyword`, which prefixes `keyword.operator`.
	(&["keyword.operator", "punctuation.accessor"], Token::Operator),
	(&["keyword", "storage.type", "storage.modifier"], Token::Keyword),
	(
		&["entity.name.function", "support.function", "meta.function-call", "variable.function"],
		Token::Function,
	),
	// Before `entity.name.tag` (TOML and YAML keys), `support.type` and
	// `variable`.
	(
		&[
			"entity.name.tag.toml",
			"entity.name.tag.yaml",
			"support.type.property-name",
			"support.variable.property",
			"meta.object-literal.key",
			"meta.mapping.key",
			"entity.other.attribute-name",
			"variable.other.member",
			"variable.other.property",
			"variable.other.object.property",
			"variable.object.property",
			"variable.other.key",
		],
		Token::Property,
	),
	(&["entity.name.tag"], Token::Tag),
	// Before `entity.name`, `variable` and the `constant` catch-all.
	(
		&[
			"constant.language",
			"constant.other",
			"support.constant",
			"entity.name.constant",
			"variable.other.enummember",
		],
		Token::Constant,
	),
	(
		&[
			"entity.name.type",
			"support.type",
			"support.class",
			"entity.name.table",
			"entity.name.section",
			"entity.name.class",
			"entity.name.struct",
			"entity.name.enum",
			"entity.name.interface",
			"entity.name.trait",
		],
		Token::Type,
	),
	(&["punctuation"], Token::Punctuation),
	(&["variable", "entity.name", "meta.path"], Token::Variable),
	(&["constant"], Token::Number),
];

/// [`SCOPE_TOKENS`] with its scopes parsed.
static SCOPE_MATCHERS: LazyLock<Vec<(Vec<Scope>, Token)>> = LazyLock::new(|| {
	SCOPE_TOKENS
		.iter()
		.map(|(scopes, token)| {
			let scopes = scopes
				.iter()
				.map(|s| Scope::new(s).expect("a valid scope"))
				.collect();
			(scopes, *token)
		})
		.collect()
});

/// The category of one scope (uncached).
fn scope_token(scope: Scope) -> Option<Token> {
	SCOPE_MATCHERS
		.iter()
		.find(|(prefixes, _)| prefixes.iter().any(|p| p.is_prefix_of(scope)))
		.map(|(_, token)| *token)
}

thread_local! {
	/// Scope → category, per thread.
	static SCOPE_CACHE: RefCell<HashMap<Scope, Option<Token>>> =
		RefCell::new(HashMap::default());
}

/// The category of a scope stack: its innermost categorized scope.
fn stack_token(stack: &ScopeStack) -> Option<Token> {
	SCOPE_CACHE.with(|cache| {
		let mut cache = cache.borrow_mut();
		stack
			.as_slice()
			.iter()
			.rev()
			.find_map(|&scope| *cache.entry(scope).or_insert_with(|| scope_token(scope)))
	})
}

/// Stateful highlighter over a stream of lines.
///
/// Carries syntect's parser state across [`Self::push`]es, so highlighting
/// a text in chunks of whole lines gives the same spans as highlighting it in
/// one push. Only the final chunk may lack a trailing newline. Without a
/// grammar every line comes back plain. A clone goes on from the same state.
/// It lexes with the grammar set of its [`Lang`] to the end, even when a
/// newer set was swapped in since ([`user_syntaxes`]).
#[derive(Clone)]
pub struct HighlightStream {
	/// Parser state; `None` passes through.
	state: Option<Parser>,
}

impl HighlightStream {
	/// A stream of `lang` source (plain without one).
	pub fn new(lang: Option<Lang>) -> Self {
		Self { state: lang.as_ref().map(Lang::fresh) }
	}

	/// The set it lexes with (`None`: plain).
	pub(super) fn grammars(&self) -> Option<&Arc<Grammars>> {
		self.state.as_ref().map(Parser::grammars)
	}

	/// Whether a grammar highlights this stream.
	pub const fn supported(&self) -> bool {
		self.state.is_some()
	}

	/// Advances one line; a tracker can skip producing spans offscreen.
	#[cfg(wasm)]
	pub(super) fn scan(
		&mut self,
		line: &str,
		emit: Option<&mut dyn FnMut(Token, Range<usize>)>,
	) -> bool {
		self
			.state
			.as_mut()
			.is_some_and(|parser| parser.scan(line, emit))
	}

	/// Highlights the next chunk: the spans of each of its lines (ranges
	/// within the line, excluding its line break).
	pub fn push(&mut self, chunk: &str) -> Vec<Spans> {
		let lines = LinesWithEndings::from(chunk);
		let Some(parser) = &mut self.state else {
			return lines.map(|_| Vec::new()).collect();
		};
		let mut failed = 0_usize;
		let out: Vec<Spans> = lines
			.map(|line| {
				let (spans, parsed) = parser.highlight(line);
				failed += usize::from(!parsed);
				spans
			})
			.collect();
		if failed > 0 {
			tracing::debug!(failed, lines = out.len(), "syntect could not parse some lines");
		}
		out
	}
}

/// Parses `line` (with its line break), advancing `parse` and `stack` for
/// `lang`, and hands `emit` each categorized run in order (within the line's
/// body, unmerged); without `emit` it only advances the state. On a parse
/// error the line stays plain and the next line starts with a fresh state.
fn scan_line(
	line: &str,
	lang: &Lang,
	parse: &mut ParseState,
	stack: &mut ScopeStack,
	mut emit: Option<&mut dyn FnMut(Token, Range<usize>)>,
) -> bool {
	let ops = match parse.parse_line(line, &lang.set.set) {
		Ok(ops) => ops,
		Err(error) => {
			tracing::debug!(grammar = lang.name(), %error, "grammar failed to parse a line");
			// Syntect may have applied some grammar transitions before it failed.
			// We haven't applied their scope operations, so reset both states.
			*parse = ParseState::new(lang.syntax());
			*stack = ScopeStack::new();
			return false;
		},
	};
	let body = line.trim_end_matches(['\n', '\r']).len();
	let mut run = |range: Range<usize>, stack: &ScopeStack| {
		let Some(emit) = emit.as_deref_mut() else {
			return;
		};
		let range = range.start.min(body)..range.end.min(body);
		if range.is_empty() {
			return;
		}
		if let Some(token) = stack_token(stack) {
			emit(token, range);
		}
	};
	let mut prev = 0;
	for (offset, op) in ops {
		let offset = offset.min(line.len());
		if offset > prev {
			run(prev..offset, stack);
		}
		prev = offset;
		// A malformed op sequence only loses styling.
		let _ = stack.apply(&op);
	}
	if prev < line.len() {
		run(prev..line.len(), stack);
	}
	true
}

/// Appends a run to a line's spans, merging it into the previous span when
/// that one has the same token and touches it.
pub fn push_merged<P: Copy + PartialEq>(
	spans: &mut Vec<(Token, Range<P>)>,
	token: Token,
	range: Range<P>,
) {
	if let Some((last, prev)) = spans.last_mut()
		&& *last == token
		&& prev.end == range.start
	{
		prev.end = range.end;
		return;
	}
	spans.push((token, range));
}

/// Shared TypeScript warm source; a macro so `concat!` can extend it for TSX.
#[cfg(native)]
macro_rules! warm_typescript {
	() => {
		r#"import { readFile } from "node:fs/promises";
import type { Foo } from "./foo";
export * from "./bar";
/** Doc comment. */
// line comment
export interface Options<T extends object = {}> { readonly name?: string; items: T[]; [key: string]: unknown }
export type Mode = "a" | "b" | `c-${string}`;
enum Color { Red = 1, Green = "g" }
declare module "x" {}
@decorator()
export abstract class Service<T> extends Base implements Api {
	#count = 0;
	private static readonly map = new Map<string, number>();
	constructor(private readonly dep: Dep) { super(); }
	get value(): number { return this.#count; }
	async *run(this: Service<T>, ...args: unknown[]): AsyncGenerator<T> {
		const { a, b: [c, ...d] } = obj ?? {};
		let re = /ab+c/gi, n = 0x1f + 1_000n + 1.5e3;
		for await (const x of stream) { yield x as T; }
		try { await fn?.(a!, <T>b); } catch (err) { throw new Error(`bad ${err}`); } finally { n++; }
		switch (a) { case 1: break; default: return; }
		const arrow = async <U,>(u: U): Promise<U> => u satisfies U;
		label: while (n-- > 0 && !done || x instanceof Y) continue label;
		return typeof x === "string" ? x : void 0;
	}
}
function f(this: void, x?: number, cb: (e: Error) => void = () => {}): asserts x is number {}
"#
	};
}

/// Representative sources [`warm`] parses: entering the common contexts of
/// the big grammars compiles their regexes, which then live in their grammar
/// set for every later parse on any thread.
#[cfg(native)]
const WARM_SNIPPETS: &[(&str, &str)] = &[
	("ts", warm_typescript!()),
	(
		"tsx",
		concat!(
			warm_typescript!(),
			r#"export const C = (p: Props) => <div className="x" onClick={() => go(p.id)}>{p.children}<Foo<T> bar /></div>;
"#
		),
	),
	(
		"js",
		r"import x from 'y';
export default async function f(a = 1, ...b) { const { c } = a; return `t${c}` ?? null; }
class A { #p = 1; static m() { return /re/g.test(this.#p); } }
",
	),
	(
		"bash",
		r#"#!/usr/bin/env bash
# comment
set -euo pipefail
export FOO="bar $HOME ${VAR:-default} $(date +%s)"
for f in *.ts; do echo "$f" | grep -E 'x+' >> out.txt 2>&1; done
if [[ -n "$1" && $# -gt 0 ]]; then cd "$(dirname "$0")" || exit 1; fi
case "$x" in a|b) echo 'one' ;; *) printf '%s\n' "$x" ;; esac
fn() { local arr=(1 2 3); echo "${arr[@]}" $((1 + 2)); }
cat <<EOF
heredoc $x
EOF
git log --oneline -n 5 && bun test || true
"#,
	),
	(
		"python",
		r#"import os
from typing import Any
@dataclass
class A(Base):
    """Doc."""
    def f(self, x: int = 1, *args, **kw) -> str:
        # comment
        s = f"v {x!r:>4}" + 'y' + r"\d" + b"z"
        return [i for i in range(10) if i % 2] or {k: v for k, v in kw.items()}
async def g(): await h(); lambda y: y ** 2
"#,
	),
	(
		"rust",
		r##"use std::collections::HashMap;
/// Doc
#[derive(Debug, Clone)]
pub struct S<'a, T: Clone> { field: &'a [T], n: u32 }
impl<T> Trait for S<'_, T> where T: Send {
    fn f(&mut self, x: Option<i64>) -> Result<(), Box<dyn Error>> {
        let v = vec![1, 2]; let s = "str\n"; let c = 'c'; let r = r#"raw"#;
        match x { Some(n) if n > 0 => println!("{n}"), _ => {} }
        Ok(())
    }
}
"##,
	),
	(
		"markdown",
		r"# Title
Some **bold**, _italic_, `code`, [link](http://x.y) and ![img](a.png).
> quote
- item
  1. nested
| a | b |
|---|---|
| 1 | 2 |
```ts
const x = 1;
```
---
",
	),
];

/// Warms the grammars, scope matchers and regexes of commonly highlighted
/// languages.
///
/// Jobs run in the user pool (one per warm snippet); this returns at once.
/// The first highlight waits on the grammars this builds. Each set
/// [`user_syntaxes`] swaps in is warmed the same way.
#[cfg(native)]
pub fn warm() {
	stencil_thread::pool(Qos::User).spawn(|| {
		let _span = tracing::debug_span!("warm_highlighter").entered();
		LazyLock::force(&SCOPE_MATCHERS);
		warm_grammars(&current());
	});
}

/// Parses each warm snippet with `grammars`, one user pool job each.
#[cfg(native)]
fn warm_grammars(grammars: &Arc<Grammars>) {
	let pool = stencil_thread::pool(Qos::User);
	for &(lang, code) in WARM_SNIPPETS {
		let grammars = Arc::clone(grammars);
		pool.spawn(move || {
			let _span = tracing::debug_span!("warm_grammar", lang).entered();
			let ss = &grammars.set;
			let Some(syntax) = find_syntax(ss, lang) else {
				tracing::debug!(lang, "no grammar to warm");
				return;
			};
			let mut parse = ParseState::new(syntax);
			for line in LinesWithEndings::from(code) {
				if let Err(e) = parse.parse_line(line, ss) {
					tracing::debug!(lang, error = %e, "warm snippet failed to parse");
					break;
				}
			}
		});
	}
}

#[cfg(all(test, native))]
mod tests {
	use super::*;

	/// The token of the first byte of `needle` on line `line` of `code`
	/// highlighted as `lang` (`None`: plain).
	fn token_at(lang: &str, code: &str, line: usize, needle: &str) -> Option<Token> {
		let spans = HighlightStream::new(Some(lookup(lang).expect("a grammar"))).push(code);
		let text = code.lines().nth(line).expect("the line");
		let at = text
			.find(needle)
			.unwrap_or_else(|| panic!("{needle:?} in {text:?}"));
		spans[line]
			.iter()
			.find(|(_, r)| r.contains(&at))
			.map(|(t, _)| *t)
	}

	/// A warm entry whose language fails to resolve is silently skipped,
	/// which would quietly bring back the first-highlight stall.
	#[test]
	fn warm_snippet_languages_resolve() {
		for (lang, _) in WARM_SNIPPETS {
			assert!(lookup(lang).is_some(), "warm snippet language {lang} has no syntax");
		}
	}

	#[test]
	fn stream_chunks_match_whole_text() {
		let code = "def f():\n\tx = \"\"\"doc\n\tstring\"\"\"\n\treturn x\n";
		let python = lookup("python");
		let whole = HighlightStream::new(python.clone()).push(code);
		let mut stream = HighlightStream::new(python);
		let chunked: Vec<Spans> = ["def f():\n", "\tx = \"\"\"doc\n\tstring\"\"\"\n", "\treturn x\n"]
			.into_iter()
			.flat_map(|chunk| stream.push(chunk))
			.collect();
		assert_eq!(chunked, whole);
		assert_eq!(whole.len(), 4);
		// The block string's second line is still a string: state carried over
		// (a bare docstring would be a documentation comment).
		assert_eq!(token_at("python", code, 2, "string"), Some(Token::String));
	}

	#[test]
	fn unknown_language_passes_through() {
		let mut stream = HighlightStream::new(None);
		assert!(!stream.supported());
		assert_eq!(stream.push("a\nb"), vec![Vec::new(), Vec::new()]);
		assert!(stream.push("").is_empty());
	}

	#[test]
	fn spans_stay_within_the_line_and_merge() {
		let code = "// one two\r\nlet x = 1;";
		let lines = HighlightStream::new(lookup("rust")).push(code);
		assert_eq!(lines.len(), 2);
		assert!(lines[0].iter().all(|(_, r)| r.end <= "// one two".len()));
		assert!(lines[1].iter().all(|(_, r)| r.end <= "let x = 1;".len()));
		// "one two" is one comment span, not one per word.
		let comment = lines[0].iter().find(|(t, _)| *t == Token::Comment);
		assert!(comment.is_some_and(|(_, r)| r.contains(&3) && r.contains(&9)), "{lines:?}");
		assert_eq!(token_at("rust", code, 1, "let"), Some(Token::Keyword));
	}

	/// Every alias must reach its own target grammar: a target with no grammar
	/// (a misspelled or renamed syntax name) leaves its language plain without
	/// any error.
	#[test]
	fn every_alias_resolves_to_its_target() {
		let set = current();
		let ss = &set.set;
		let wrong: Vec<_> = LANG_ALIASES
			.iter()
			.flat_map(|(aliases, target)| aliases.iter().map(move |alias| (*alias, *target)))
			.filter_map(|(alias, target)| {
				let want = ss
					.find_syntax_by_name(target)
					.or_else(|| ss.find_syntax_by_token(target))
					.map(|syntax| Lang::of(&set, syntax));
				let found = lookup(alias);
				(want.is_none() || found != want).then_some((alias, target, found))
			})
			.collect();
		assert!(wrong.is_empty(), "aliases missing their target (alias, target, found): {wrong:?}");
	}

	/// Code inside a Python f-string's `{…}` painted as string: the grammar
	/// clears `string` there but keeps `meta.string` around the whole literal,
	/// which counted as string.
	#[test]
	fn interpolated_code_is_not_string() {
		let code = "s = f\"a {b} c\"\n";
		assert_eq!(token_at("python", code, 0, "a "), Some(Token::String));
		assert_eq!(token_at("python", code, 0, "b}"), None);
		assert_eq!(token_at("python", code, 0, " c"), Some(Token::String));
	}

	/// Every vendored grammar parses a representative line without a parse
	/// error (an include it can't resolve in bat's set would fail here).
	#[test]
	fn vendored_grammars_parse() {
		for (lang, code) in [
			("cmake", "cmake_minimum_required(VERSION 3.10)\nstring(REGEX MATCH \"a+\" out \"aa\")\n"),
			("ini", "[s]\nk=v ; c\n"),
			("gitignore", "# c\n!/target/*.rs\n"),
			("kt", "fun main() { val s = \"x$y\" }\n"),
			("sk", "kernel k(a: global bf16[M, K]) threads(128) { let x = a[0, 0]; }\n"),
			("blade", "@if($a) {{ $b }} @endif\n@php $c = 1; @endphp\n{{-- note --}}\n"),
		] {
			let mut parser = lookup(lang).unwrap_or_else(|| panic!("{lang}")).fresh();
			for line in LinesWithEndings::from(code) {
				assert!(parser.scan(line, None), "{lang}: {line:?}");
			}
		}
	}

	#[test]
	fn sklang_folds_into_tokens() {
		let code = "// head\nkernel gemm[BK: int = 16](a: global bf16[M, K], out: global f32[8]) \
		            threads(256) grid(1) {\n\tpipe ab: stages(4) { a: bf16x2[8, BK] }\n\tvar acc: \
		            warpgroup f32[64, 8] = 0.0;\n\tconsume ab @defer(1) { acc += ab.a @ ab.b.T; \
		            }\n\tfor i in tid..0xFF step nthreads { out[i] = max(warp.sum(1_000), 1e-5) as \
		            f32; }\n}\n";
		assert_eq!(token_at("sk", code, 0, "head"), Some(Token::Comment));
		assert_eq!(token_at("sk", code, 1, "kernel"), Some(Token::Keyword));
		assert_eq!(token_at("sk", code, 1, "gemm"), Some(Token::Function));
		assert_eq!(token_at("sk", code, 1, "int"), Some(Token::Type));
		assert_eq!(token_at("sk", code, 1, "global"), Some(Token::Keyword));
		assert_eq!(token_at("sk", code, 1, "bf16"), Some(Token::Type));
		assert_eq!(token_at("sk", code, 1, "threads"), Some(Token::Keyword));
		assert_eq!(token_at("sk", code, 1, "grid"), Some(Token::Keyword));
		assert_eq!(token_at("sk", code, 2, "ab"), Some(Token::Type));
		assert_eq!(token_at("sk", code, 2, "stages"), Some(Token::Keyword));
		assert_eq!(token_at("sk", code, 2, "bf16x2"), Some(Token::Type));
		assert_eq!(token_at("sk", code, 3, "acc"), Some(Token::Variable));
		assert_eq!(token_at("sk", code, 3, "warpgroup"), Some(Token::Keyword));
		assert_eq!(token_at("sk", code, 3, "0.0"), Some(Token::Number));
		assert_eq!(token_at("sk", code, 4, "defer"), Some(Token::Macro));
		// Matmul has a space after its `@`: an operator, not an attribute.
		assert_eq!(token_at("sk", code, 4, "@ ab"), Some(Token::Operator));
		assert_eq!(token_at("sk", code, 5, "for"), Some(Token::Keyword));
		assert_eq!(token_at("sk", code, 5, "tid"), Some(Token::Constant));
		assert_eq!(token_at("sk", code, 5, "0xFF"), Some(Token::Number));
		assert_eq!(token_at("sk", code, 5, "max"), Some(Token::Function));
		assert_eq!(token_at("sk", code, 5, "warp.sum"), Some(Token::Function));
		assert_eq!(token_at("sk", code, 5, "1_000"), Some(Token::Number));
		assert_eq!(token_at("sk", code, 5, "1e-5"), Some(Token::Number));
		assert_eq!(token_at("sk", code, 5, "as"), Some(Token::Operator));
		// Indexing is not a call.
		assert_eq!(token_at("sk", code, 5, "out["), None);
	}

	/// A user grammar's language resolves by extension and name, wins over a
	/// built-in grammar claiming the same, and a broken file is skipped
	/// without costing the rest.
	#[test]
	fn user_grammars_join_and_override() {
		let dir = tempfile::tempdir().expect("a temp dir");
		let write = |name: &str, src: &str| {
			std::fs::write(dir.path().join(name), src).expect("a written grammar");
		};
		write(
			"zed.sublime-syntax",
			"%YAML 1.2\n---\nname: Zed\nfile_extensions: [zed]\nscope: source.zed\ncontexts:\n  \
			 main:\n    - match: '\\bwidget\\b'\n      scope: keyword.control.zed\n    - match: \
			 '#.*'\n      scope: comment.line.zed\n",
		);
		// Replaces the built-in `.ini`.
		write(
			"ini.sublime-syntax",
			"%YAML 1.2\n---\nname: INI\nfile_extensions: [ini]\nscope: source.ini\ncontexts:\n  \
			 main:\n    - match: 'mine'\n      scope: keyword.control.ini\n",
		);
		write("broken.sublime-syntax", "name: [unclosed\n");
		write(
			"badregex.sublime-syntax",
			"%YAML 1.2\n---\nname: Bad\nfile_extensions: [bad]\nscope: source.bad\ncontexts:\n  \
			 main:\n    - match: '(unclosed'\n      scope: keyword.control.bad\n",
		);
		write(
			"badref.sublime-syntax",
			"%YAML 1.2\n---\nname: Ref\nfile_extensions: [ref]\nscope: source.ref\ncontexts:\n  \
			 main:\n    - match: 'x'\n      push: nowhere\n",
		);
		write("notes.txt", "not a grammar");
		let grammars = Arc::new(build(&read_grammar_files(&[dir.path().to_path_buf()]), 0));
		let set = &grammars.set;
		let find = |token: &str| set.find_syntax_by_token(token).map(|s| s.name.as_str());
		assert_eq!(find("zed"), Some("Zed"));
		assert_eq!(find("ini"), Some("INI"));
		assert_eq!(find("bad"), None);
		// An unresolved context reference links to nothing, as in any set.
		assert_eq!(find("ref"), Some("Ref"));
		assert_eq!(find("rs"), Some("Rust"));
		let ini = set.find_syntax_by_token("ini").expect("INI");
		assert_eq!(ini.file_extensions, ["ini"], "the user's INI replaced bat's");
		let mut parser = lookup_in(&grammars, "zed").expect("Zed").fresh();
		let (tokens, parsed) = parser.highlight("widget # c\n");
		assert!(parsed);
		assert_eq!(tokens, [(Token::Keyword, 0..6), (Token::Comment, 7..10)]);
	}

	#[test]
	fn lazy_regex_error_discards_line_and_resets_state() {
		use stencil_syntax::parsing::{
			ParsingError, Regex, SyntaxSetBuilder, syntax_definition::Pattern,
		};

		let mut grammar = SyntaxDefinition::load_from_str(
			r#"name: Broken
scope: source.broken
contexts:
  main:
    - match: 'word'
      scope: keyword.control.broken
    - match: '^>'
      push: outer
  outer:
    - meta_scope: comment.block.broken
    - match: '"'
      push: broken
  broken:
    - meta_scope: string.quoted.broken
    - match: '"'
      pop: true
"#,
			true,
			None,
		)
		.expect("a grammar with a nested context");
		// Simulate a bad lazy compile from a grammar dump after the parser has
		// pushed a nested context in a line that also has an earlier scope.
		let broken = grammar
			.contexts
			.get_mut("broken")
			.expect("the nested context");
		let Pattern::Match(pattern) = &mut broken.patterns[0] else {
			panic!("expected the closing quote pattern");
		};
		pattern.regex = Regex::new("(".into());
		let mut builder = SyntaxSetBuilder::new();
		builder.add(grammar);
		let set = Arc::new(Grammars { set: builder.build(), builtin: 0, generation: 0 });
		let lang = lookup_in(&set, "Broken").expect("Broken");
		let open = ">open\n";
		let line = "text \"word\n";
		let mut parse = ParseState::new(lang.syntax());
		parse
			.parse_line(open, &set.set)
			.expect("the outer context opens");
		assert!(matches!(parse.parse_line(line, &set.set), Err(ParsingError::RegexCompileError(_))));

		let mut parser = lang.fresh();
		assert!(parser.scan(open, None));
		assert_eq!(parser.highlight(line), (vec![], false));
		assert_eq!(parser.highlight("word plain\n"), (vec![(Token::Keyword, 0..4)], true));
	}

	#[test]
	fn missing_user_folder_adds_nothing() {
		assert!(read_grammar_files(&[PathBuf::from("/nonexistent/stencil/syntaxes")]).is_empty());
	}

	/// A grammar `name` for files `*.ext` scoping the word `widget` as
	/// `scope`.
	fn widget_grammar(name: &str, ext: &str, scope: &str) -> String {
		format!(
			"%YAML 1.2\n---\nname: {name}\nfile_extensions: [{ext}]\nscope: \
			 source.{ext}\ncontexts:\n  main:\n    - match: '\\bwidget\\b'\n      scope: {scope}\n"
		)
	}

	/// Sources are files and folders, later ones winning: a file listed
	/// after a folder overrides the folder's grammar of the same extension.
	#[test]
	fn later_sources_win() {
		let dir = tempfile::tempdir().expect("a temp dir");
		let folder = dir.path().join("grammars");
		std::fs::create_dir(&folder).expect("a folder");
		std::fs::write(folder.join("a.sublime-syntax"), widget_grammar("A", "wid", "comment.a"))
			.expect("a grammar");
		let file = dir.path().join("b.sublime-syntax");
		std::fs::write(&file, widget_grammar("B", "wid", "keyword.b")).expect("a grammar");
		let missing = dir.path().join("missing");
		let set = build(&read_grammar_files(&[folder.clone(), file.clone(), missing.clone()]), 0).set;
		assert_eq!(set.find_syntax_by_token("wid").map(|s| s.name.as_str()), Some("B"));
		let set = build(&read_grammar_files(&[file, folder, missing]), 0).set;
		assert_eq!(set.find_syntax_by_token("wid").map(|s| s.name.as_str()), Some("A"));
	}

	/// A user grammar is listed by a word a code block can name it with, and
	/// only when that word highlights with it.
	#[test]
	fn user_languages_are_words_that_reach_their_grammar() {
		let dir = tempfile::tempdir().expect("a temp dir");
		let write = |file: &str, src: String| {
			std::fs::write(dir.path().join(file), src).expect("a written grammar");
		};
		write("a.sublime-syntax", widget_grammar("Systemd", "service", "keyword.a"));
		write("b.sublime-syntax", widget_grammar("Caddy Config", "Caddyfile", "keyword.b"));
		// `sh` is an alias of the built-in Bash, and the name is two words.
		write("c.sublime-syntax", widget_grammar("My Shell", "sh", "keyword.c"));
		write(
			"d.sublime-syntax",
			widget_grammar("Partial", "partial", "keyword.d")
				.replace("scope: source.partial", "hidden: true\nscope: source.partial"),
		);
		// The later of two grammars of one name takes it.
		write("e.sublime-syntax", widget_grammar("Twice", "one", "keyword.e"));
		write("f.sublime-syntax", widget_grammar("Twice", "two", "keyword.f"));
		let grammars = build(&read_grammar_files(&[dir.path().to_path_buf()]), 0);
		assert_eq!(user_languages_in(&grammars), ["systemd", "caddyfile", "one", "twice"]);
		assert!(user_languages_in(&build(&[], 0)).is_empty(), "built-in grammars are not listed");
	}

	/// C++20 module extensions fall back to the built-in `C++` grammar when
	/// unclaimed, while a custom user grammar registering one of those
	/// extensions still wins through [`language_in`].
	#[test]
	fn cpp_module_extensions_fall_back_to_cpp_and_respect_user_overrides() {
		let builtin = Arc::new(build(&[], 0));
		for path in [
			"src/math.cppm",
			"src/math.ixx",
			"src/math.mxx",
			"src/math.ccm",
			"src/math.cxxm",
			"src/Math.CPPM",
		] {
			assert_eq!(
				language_in(&builtin, path).map(|lang| lang.name().to_owned()),
				Some(String::from("C++")),
				"{path}"
			);
		}

		let dir = tempfile::tempdir().expect("a temp dir");
		let file = dir.path().join("cpp-modules.sublime-syntax");
		std::fs::write(&file, widget_grammar("C++ Modules", "ixx", "keyword.cppm"))
			.expect("a grammar");
		let custom = Arc::new(build(&read_grammar_files(&[file]), 1));
		assert_eq!(
			language_in(&custom, "src/math.ixx").map(|lang| lang.name().to_owned()),
			Some(String::from("C++ Modules"))
		);
		assert_eq!(
			language_in(&custom, "src/math.cppm").map(|lang| lang.name().to_owned()),
			Some(String::from("C++"))
		);
	}

	/// After the set was first used, a swap brings in a grammar added since:
	/// it resolves by name and by path, from a new generation.
	#[test]
	fn a_swap_resolves_a_grammar_added_after_first_use() {
		let dir = tempfile::tempdir().expect("a temp dir");
		assert!(!user_syntaxes(vec![dir.path().to_path_buf()]), "recorded before first use");
		let rust = lookup("rust").expect("rust");
		assert_eq!(lookup("zedswap"), None);
		assert_eq!(generation(), 0);
		std::fs::write(
			dir.path().join("zed.sublime-syntax"),
			widget_grammar("ZedSwap", "zedswap", "keyword.control.zed"),
		)
		.expect("a grammar");
		assert!(user_syntaxes(vec![dir.path().to_path_buf()]));
		assert_eq!(generation(), 1);
		let lang = lookup("zedswap").expect("the added grammar");
		assert_eq!(lang.name(), "ZedSwap");
		assert_eq!(lang.generation(), 1);
		assert_eq!(language("src/a.zedswap"), Some(lang));
		// The same grammar of the old set and of the new one differ.
		assert_ne!(lookup("rust"), Some(rust));
	}

	/// Unchanged grammars rebuild nothing; a changed file, a removed one or
	/// another order swap.
	#[test]
	fn unchanged_sources_keep_the_set() {
		let dir = tempfile::tempdir().expect("a temp dir");
		let a = dir.path().join("a.sublime-syntax");
		let b = dir.path().join("b.sublime-syntax");
		std::fs::write(&a, widget_grammar("KeepA", "keepa", "keyword.a")).expect("a grammar");
		std::fs::write(&b, widget_grammar("KeepB", "keepb", "keyword.b")).expect("a grammar");
		assert!(lookup("rust").is_some());
		assert!(user_syntaxes(vec![dir.path().to_path_buf()]));
		let rust = lookup("rust").expect("rust");
		assert!(!user_syntaxes(vec![dir.path().to_path_buf()]));
		assert!(!user_syntaxes(vec![a.clone(), b.clone()]), "the same files in the same order");
		assert_eq!(generation(), 1);
		assert_eq!(lookup("rust"), Some(rust), "the set stayed");
		assert!(user_syntaxes(vec![b.clone(), a.clone()]), "another order");
		std::fs::write(&a, widget_grammar("KeepA", "keepa", "comment.a")).expect("a grammar");
		assert!(user_syntaxes(vec![b.clone(), a.clone()]), "changed contents");
		std::fs::remove_file(&a).expect("removed");
		assert!(user_syntaxes(vec![b, a]), "a removed file");
		assert_eq!(generation(), 4);
		assert_eq!(lookup("keepa"), None);
	}

	/// A stream started before a swap lexes on with its own set: the same
	/// spans as a stream that never saw a swap, though the grammar changed.
	#[test]
	fn a_stream_keeps_its_set_across_a_swap() {
		let dir = tempfile::tempdir().expect("a temp dir");
		let file = dir.path().join("zed.sublime-syntax");
		std::fs::write(&file, widget_grammar("ZedKeep", "zedkeep", "keyword.control.zed"))
			.expect("a grammar");
		assert!(!user_syntaxes(vec![file.clone()]));
		let lang = lookup("zedkeep").expect("the grammar");
		let mut before = HighlightStream::new(Some(lang.clone()));
		let mut rust = HighlightStream::new(lookup("rust"));
		assert_eq!(before.push("widget\n"), [vec![(Token::Keyword, 0..6)]]);
		let mut want = rust.clone();
		let want = want.push("let s = \"x\";\n");
		std::fs::write(&file, widget_grammar("ZedKeep", "zedkeep", "comment.line.zed"))
			.expect("a grammar");
		assert!(user_syntaxes(vec![file]));
		assert_eq!(before.push("a widget\n"), [vec![(Token::Keyword, 2..8)]]);
		assert_eq!(rust.push("let s = \"x\";\n"), want);
		let after = lookup("zedkeep").expect("the grammar");
		assert_ne!(after, lang, "a grammar of the new set");
		assert_eq!(HighlightStream::new(Some(after)).push("widget\n"), [vec![(
			Token::Comment,
			0..6
		)]]);
	}

	#[test]
	fn ini_folds_into_tokens() {
		let code = "; top\n[core]\nname = \"x y\" # c\nsize: 12\nbare = some value\nok=true\n";
		assert_eq!(token_at("ini", code, 0, "top"), Some(Token::Comment));
		assert_eq!(token_at("ini", code, 1, "core"), Some(Token::Type));
		assert_eq!(token_at("ini", code, 2, "name"), Some(Token::Property));
		assert_eq!(token_at("ini", code, 2, "x y"), Some(Token::String));
		assert_eq!(token_at("ini", code, 2, "c"), Some(Token::Comment));
		assert_eq!(token_at("ini", code, 3, "12"), Some(Token::Number));
		assert_eq!(token_at("ini", code, 4, "some value"), Some(Token::String));
		assert_eq!(token_at("ini", code, 5, "true"), Some(Token::Constant));
	}

	#[test]
	fn toml_folds_into_tokens() {
		let code = "# top\n[package]\nname = \"stencil\"\nversion = 3\nok = true\n[[bin]]\n";
		assert_eq!(token_at("toml", code, 0, "top"), Some(Token::Comment));
		assert_eq!(token_at("toml", code, 1, "package"), Some(Token::Type));
		assert_eq!(token_at("toml", code, 1, "["), Some(Token::Punctuation));
		assert_eq!(token_at("toml", code, 2, "name"), Some(Token::Property));
		assert_eq!(token_at("toml", code, 2, "stencil"), Some(Token::String));
		assert_eq!(token_at("toml", code, 3, "3"), Some(Token::Number));
		assert_eq!(token_at("toml", code, 4, "true"), Some(Token::Constant));
		assert_eq!(token_at("toml", code, 5, "bin"), Some(Token::Type));
	}

	/// Regression: unclosed `test('…', async () => {` lines nested syntect's
	/// old JavaScript grammar past its stack cap, where it grew the stack
	/// without consuming input and highlighting never returned.
	#[test]
	fn deeply_nested_javascript_returns() {
		let code = "test('example', async () => {\n".repeat(20);
		let (tx, rx) = flume::unbounded();
		stencil_thread::Builder::new("nested-js", stencil_thread::Qos::User)
			.spawn(move || {
				let _ = tx.send(HighlightStream::new(lookup("javascript")).push(&code).len());
			})
			.expect("spawned the highlighting thread");
		let lines = rx
			.recv_timeout(std::time::Duration::from_secs(10))
			.expect("highlighting nested JavaScript did not return");
		assert_eq!(lines, 20);
	}

	#[test]
	fn language_by_path() {
		let name = |path: &str| language(path).map(|lang| lang.name().to_owned());
		assert_eq!(name("src/main.rs").as_deref(), Some("Rust"));
		assert_eq!(name("a/b.ts").as_deref(), Some("TypeScript"));
		assert_eq!(name("App.TSX").as_deref(), Some("TypeScriptReact"));
		assert_eq!(name("x.mjs").as_deref(), Some("JavaScript (Babel)"));
		assert_eq!(name("sub/Makefile").as_deref(), Some("Makefile"));
		assert_eq!(name("page.astro").as_deref(), Some("Astro"));
		// A compound extension a grammar lists beats the last one.
		assert_eq!(name("resources/views/x.blade.php").as_deref(), Some("Blade"));
		assert_eq!(name("x.php").as_deref(), Some("PHP"));
		assert_eq!(name("flake.nix").as_deref(), Some("Nix"));
		assert_eq!(name("shaders/blur.wgsl").as_deref(), Some("WGSL"));
		assert_eq!(name("Common.hlsli").as_deref(), Some("HLSL"));
		assert_eq!(name("post.fx").as_deref(), Some("HLSL"));
		assert_eq!(name("Shaders.metal").as_deref(), Some("Metal"));
		assert_eq!(name("kernels/scan.cu").as_deref(), Some("CUDA"));
		assert_eq!(name("include/reduce.CUH").as_deref(), Some("CUDA"));
		assert_eq!(name("build/scale.ptx").as_deref(), Some("PTX"));
		assert_eq!(name("plugins/init.luau").as_deref(), Some("Lua"));
		assert_eq!(name("src/app.gleam").as_deref(), Some("Gleam"));
		assert_eq!(name("opt/a.ll").as_deref(), Some("LLVM IR"));
		assert_eq!(name("arch/arm64/kernel/head.S").as_deref(), Some("ARM64 Assembly"));
		assert_eq!(name("runtime/asm_amd64.s").as_deref(), Some("x86 Assembly"));
		assert_eq!(name("start.s").as_deref(), Some(assembly(Isa::HOST)));
		assert_eq!(name("win/arm64/thunk.asm").as_deref(), Some("ARM64 Assembly"));
		assert_eq!(name("boot.asm").as_deref(), Some("x86 Assembly"));
		assert_eq!(name("src/main.zig").as_deref(), Some("Zig"));
		assert_eq!(name("App.vue").as_deref(), Some("Vue Component"));
		// An alias beats a grammar claiming the extension (GLSL's `.fs`).
		assert_eq!(name("Program.fs").as_deref(), Some("F#"));
		// A whole file name a grammar lists beats its extension.
		assert_eq!(name("app/requirements.txt").as_deref(), Some("Requirements.txt"));
		assert_eq!(name("notes.txt").as_deref(), Some("Plain Text"));
		assert_eq!(name("README").as_deref(), None);
		assert_eq!(name("data.unknownext").as_deref(), None);
	}

	#[test]
	fn highlights_nix_vendored_syntax() {
		let code = "{ pkgs ? import <nixpkgs> {} }:\nlet message = \"hello\"; in pkgs.writeText \
		            \"msg\" message # greeting\n";
		assert_eq!(token_at("nix", code, 1, "let"), Some(Token::Keyword));
		assert_eq!(token_at("nix", code, 1, "hello"), Some(Token::String));
		assert_eq!(token_at("nix", code, 1, "greeting"), Some(Token::Comment));
	}

	#[test]
	fn nix_string_escapes_keep_the_string_open() {
		for escape in [r#"\""#, r"\\", r"\${HOME}", "$${HOME}"] {
			let code = format!("{{\n  a = \"x {escape} y\n    tail\";\n  b = true;\n}}\n");
			assert_eq!(token_at("nix", &code, 2, "tail"), Some(Token::String), "{escape}");
			assert_eq!(token_at("nix", &code, 3, "true"), Some(Token::Constant), "{escape}");
		}
		for escape in ["''$", "''${HOME}", "'''", r"''\n", r"''\'", "$${HOME}"] {
			let code = format!("{{\n  a = ''\n    x {escape} y\n    tail\n  '';\n  b = true;\n}}\n");
			assert_eq!(token_at("nix", &code, 3, "tail"), Some(Token::String), "{escape}");
			assert_eq!(token_at("nix", &code, 5, "true"), Some(Token::Constant), "{escape}");
		}
		let code = "a = ''x ${pkgs} y''; b = ''''; c = true;\n";
		assert_eq!(token_at("nix", code, 0, "pkgs"), Some(Token::Variable));
		assert_eq!(token_at("nix", code, 0, " y"), Some(Token::String));
		assert_eq!(token_at("nix", code, 0, "true"), Some(Token::Constant));
		for code in ["a = \"$${HOME}\";\n", "a = ''$${HOME}'';\n"] {
			assert_eq!(token_at("nix", code, 0, "HOME"), Some(Token::String), "{code}");
		}
		let code = "a = \"${f { x = c.${s}; } pkgs} y\"; b = true;\n";
		assert_eq!(token_at("nix", code, 0, "pkgs"), Some(Token::Variable));
		assert_eq!(token_at("nix", code, 0, " y"), Some(Token::String));
		assert_eq!(token_at("nix", code, 0, "true"), Some(Token::Constant));
		// An escaped line end.
		let code = "a = ''\n  x ''\\\n  tail\n'';\nb = true;\n";
		assert_eq!(token_at("nix", code, 2, "tail"), Some(Token::String));
		assert_eq!(token_at("nix", code, 4, "true"), Some(Token::Constant));
	}

	#[test]
	fn highlights_mermaid_vendored_syntax() {
		assert!(lookup("mmd").is_some());
		let code = "graph TD\n  A[\"Start\"] --> B\n  %% note\n";
		assert_eq!(token_at("mermaid", code, 0, "graph"), Some(Token::Keyword));
		assert_eq!(token_at("mermaid", code, 1, "Start"), Some(Token::String));
		assert_eq!(token_at("mermaid", code, 1, "-->"), Some(Token::Operator));
		assert_eq!(token_at("mermaid", code, 2, "note"), Some(Token::Comment));
	}

	#[test]
	fn wgsl_folds_into_tokens() {
		let code = "/* outer /* nested */ still */\nstruct VertexOutput { @builtin(position) pos: \
		            vec4f, }\n@group(0) @binding(1) var<storage, read_write> buf: array<vec4<f32>, \
		            4>;\n@vertex fn vs_main(@location(0) uv: vec2f) -> VertexOutput {\n\tlet lt = i \
		            < n && j > m; // cmp\n\treturn VertexOutput(vec4f(uv, 0.5h, 1.0), 0x1fu);\n}\n";
		assert_eq!(token_at("wgsl", code, 0, "still"), Some(Token::Comment));
		assert_eq!(token_at("wgsl", code, 1, "struct"), Some(Token::Keyword));
		assert_eq!(token_at("wgsl", code, 1, "VertexOutput"), Some(Token::Type));
		assert_eq!(token_at("wgsl", code, 1, "@builtin"), Some(Token::Macro));
		assert_eq!(token_at("wgsl", code, 1, "position"), None);
		assert_eq!(token_at("wgsl", code, 1, "vec4f"), Some(Token::Type));
		assert_eq!(token_at("wgsl", code, 2, "<"), Some(Token::Punctuation));
		assert_eq!(token_at("wgsl", code, 2, "storage"), Some(Token::Keyword));
		assert_eq!(token_at("wgsl", code, 2, "read_write"), Some(Token::Keyword));
		assert_eq!(token_at("wgsl", code, 2, "array"), Some(Token::Type));
		assert_eq!(token_at("wgsl", code, 2, "f32"), Some(Token::Keyword));
		assert_eq!(token_at("wgsl", code, 2, "4>"), Some(Token::Number));
		assert_eq!(token_at("wgsl", code, 3, "vs_main"), Some(Token::Function));
		assert_eq!(token_at("wgsl", code, 3, "->"), Some(Token::Punctuation));
		// A comparison opens no template list.
		assert_eq!(token_at("wgsl", code, 4, "<"), Some(Token::Operator));
		assert_eq!(token_at("wgsl", code, 4, "cmp"), Some(Token::Comment));
		assert_eq!(token_at("wgsl", code, 5, "return"), Some(Token::Keyword));
		assert_eq!(token_at("wgsl", code, 5, "0.5h"), Some(Token::Number));
		assert_eq!(token_at("wgsl", code, 5, "0x1fu"), Some(Token::Number));
	}

	#[test]
	fn hlsl_folds_into_tokens() {
		let code = "#include \"common.hlsli\"\ncbuffer Frame : register(b0) { float4x4 ViewProj; \
		            };\nTexture2D<float4> tex : register(t0);\n[numthreads(8, 8, 1)]\nvoid \
		            main(uint3 id : SV_DispatchThreadID, linear float2 uv : TEXCOORD0) {\n\tfloat \
		            sample = a < b ? c : d; /* end */\n\tresult[id.xy] = tex.SampleLevel(samp, uv, \
		            0) * 0.5f;\n}\n";
		assert_eq!(token_at("hlsl", code, 0, "#include"), Some(Token::Keyword));
		assert_eq!(token_at("hlsl", code, 0, "common"), Some(Token::String));
		assert_eq!(token_at("hlsl", code, 1, "cbuffer"), Some(Token::Keyword));
		assert_eq!(token_at("hlsl", code, 1, "Frame"), Some(Token::Type));
		assert_eq!(token_at("hlsl", code, 1, "register"), Some(Token::Keyword));
		assert_eq!(token_at("hlsl", code, 1, "float4x4"), Some(Token::Type));
		assert_eq!(token_at("hlsl", code, 1, "ViewProj"), None);
		assert_eq!(token_at("hlsl", code, 2, "Texture2D"), Some(Token::Type));
		assert_eq!(token_at("hlsl", code, 2, "<"), Some(Token::Punctuation));
		assert_eq!(token_at("hlsl", code, 3, "numthreads"), Some(Token::Macro));
		assert_eq!(token_at("hlsl", code, 3, "8"), Some(Token::Number));
		assert_eq!(token_at("hlsl", code, 4, "main"), Some(Token::Function));
		assert_eq!(token_at("hlsl", code, 4, "uint3"), Some(Token::Type));
		assert_eq!(token_at("hlsl", code, 4, "SV_DispatchThreadID"), Some(Token::Keyword));
		assert_eq!(token_at("hlsl", code, 4, "linear"), Some(Token::Keyword));
		assert_eq!(token_at("hlsl", code, 4, "TEXCOORD0"), Some(Token::Keyword));
		// Modifier words used as names, a comparison and a ternary's false
		// branch stay ordinary code.
		assert_eq!(token_at("hlsl", code, 5, "sample"), None);
		assert_eq!(token_at("hlsl", code, 5, "<"), Some(Token::Operator));
		assert_eq!(token_at("hlsl", code, 5, "d;"), None);
		assert_eq!(token_at("hlsl", code, 5, "end"), Some(Token::Comment));
		assert_eq!(token_at("hlsl", code, 6, "["), Some(Token::Punctuation));
		assert_eq!(token_at("hlsl", code, 6, "SampleLevel"), Some(Token::Function));
		assert_eq!(token_at("hlsl", code, 6, "0.5f"), Some(Token::Number));
	}

	#[test]
	fn metal_folds_into_tokens() {
		let code = "#include <metal_stdlib>\nusing namespace metal;\nstruct VertexOut { float4 \
		            position [[position]]; half2 uv [[user(locn0)]]; };\nfragment half4 \
		            frag(VertexOut in [[stage_in]], texture2d<half, access::sample> tex \
		            [[texture(0)]], constant float &k [[buffer(1)]]) {\n\tchar c = 'x'; uint n = \
		            1'000u;\n\treturn tex.sample(s, float2(in.uv)) * half(k > 0.5h);\n}\n";
		assert_eq!(token_at("metal", code, 0, "#include"), Some(Token::Keyword));
		assert_eq!(token_at("metal", code, 0, "metal_stdlib"), Some(Token::String));
		assert_eq!(token_at("metal", code, 1, "namespace"), Some(Token::Keyword));
		assert_eq!(token_at("metal", code, 2, "VertexOut"), Some(Token::Type));
		assert_eq!(token_at("metal", code, 2, "float4"), Some(Token::Type));
		assert_eq!(token_at("metal", code, 2, "position "), None);
		assert_eq!(token_at("metal", code, 2, "[["), Some(Token::Punctuation));
		assert_eq!(token_at("metal", code, 2, "position]]"), Some(Token::Macro));
		assert_eq!(token_at("metal", code, 2, "user"), Some(Token::Macro));
		assert_eq!(token_at("metal", code, 2, "locn0"), None);
		assert_eq!(token_at("metal", code, 3, "fragment"), Some(Token::Keyword));
		assert_eq!(token_at("metal", code, 3, "half4"), Some(Token::Type));
		assert_eq!(token_at("metal", code, 3, "frag("), Some(Token::Function));
		assert_eq!(token_at("metal", code, 3, "stage_in"), Some(Token::Macro));
		assert_eq!(token_at("metal", code, 3, "texture2d"), Some(Token::Type));
		assert_eq!(token_at("metal", code, 3, "half,"), Some(Token::Keyword));
		assert_eq!(token_at("metal", code, 3, "::"), Some(Token::Operator));
		assert_eq!(token_at("metal", code, 3, "texture("), Some(Token::Macro));
		assert_eq!(token_at("metal", code, 3, "constant"), Some(Token::Keyword));
		assert_eq!(token_at("metal", code, 3, "buffer"), Some(Token::Macro));
		assert_eq!(token_at("metal", code, 4, "'x'"), Some(Token::String));
		assert_eq!(token_at("metal", code, 4, "1'000u"), Some(Token::Number));
		assert_eq!(token_at("metal", code, 5, "return"), Some(Token::Keyword));
		assert_eq!(token_at("metal", code, 5, "sample"), Some(Token::Function));
		assert_eq!(token_at("metal", code, 5, ">"), Some(Token::Operator));
		assert_eq!(token_at("metal", code, 5, "0.5h"), Some(Token::Number));
	}

	#[test]
	fn cuda_folds_into_tokens() {
		let code = "#include <cuda_runtime.h>\ntemplate <typename T>\n__global__ void \
		            __launch_bounds__(256) scale(T *__restrict__ out, const float4 *in, int n) \
		            {\n\t__shared__ __half tile[256];\n\tint i = blockIdx.x * blockDim.x + \
		            threadIdx.x;\n\tif (i < n) out[i] = in[i].x * 2.0f;\n}\nvoid run() {\n\tdim3 \
		            grid((n + 255) / 256);\n\tscale<float><<<grid, 256, 0, stream>>>(out, in, n >> \
		            1);\n\tcudaError_t err = cudaMemcpy(h, d, bytes, cudaMemcpyDeviceToHost);\n#if \
		            __CUDA_ARCH__ >= 800\n\tconst char *src = R\"x(__global__ void k() {})x\";\n}\n";
		assert_eq!(token_at("cuda", code, 0, "#include"), Some(Token::Keyword));
		assert_eq!(token_at("cuda", code, 0, "cuda_runtime"), Some(Token::String));
		assert_eq!(token_at("cuda", code, 1, "typename"), Some(Token::Keyword));
		assert_eq!(token_at("cuda", code, 2, "__global__"), Some(Token::Keyword));
		assert_eq!(token_at("cuda", code, 2, "__launch_bounds__"), Some(Token::Macro));
		assert_eq!(token_at("cuda", code, 2, "256"), Some(Token::Number));
		assert_eq!(token_at("cuda", code, 2, "scale"), Some(Token::Function));
		assert_eq!(token_at("cuda", code, 2, "__restrict__"), Some(Token::Keyword));
		assert_eq!(token_at("cuda", code, 2, "float4"), Some(Token::Type));
		assert_eq!(token_at("cuda", code, 3, "__shared__"), Some(Token::Keyword));
		assert_eq!(token_at("cuda", code, 3, "__half"), Some(Token::Type));
		assert_eq!(token_at("cuda", code, 4, "blockIdx"), Some(Token::Variable));
		assert_eq!(token_at("cuda", code, 4, "threadIdx"), Some(Token::Variable));
		// A comparison opens no template list.
		assert_eq!(token_at("cuda", code, 5, "<"), Some(Token::Operator));
		assert_eq!(token_at("cuda", code, 5, "2.0f"), Some(Token::Number));
		assert_eq!(token_at("cuda", code, 8, "dim3"), Some(Token::Type));
		// A launch: the kernel is a call, `<<<`/`>>>` bracket its
		// configuration, and shifts stay operators.
		assert_eq!(token_at("cuda", code, 9, "scale"), Some(Token::Function));
		assert_eq!(token_at("cuda", code, 9, "<<<"), Some(Token::Punctuation));
		assert_eq!(token_at("cuda", code, 9, "stream"), None);
		assert_eq!(token_at("cuda", code, 9, ">>>"), Some(Token::Punctuation));
		assert_eq!(token_at("cuda", code, 9, ">> 1"), Some(Token::Operator));
		assert_eq!(token_at("cuda", code, 10, "cudaError_t"), Some(Token::Type));
		assert_eq!(token_at("cuda", code, 10, "cudaMemcpy("), Some(Token::Function));
		assert_eq!(token_at("cuda", code, 10, "cudaMemcpyDeviceToHost"), Some(Token::Constant));
		assert_eq!(token_at("cuda", code, 11, "#if"), Some(Token::Keyword));
		assert_eq!(token_at("cuda", code, 11, "__CUDA_ARCH__"), Some(Token::Macro));
		// A raw string ends only at its own delimiter.
		assert_eq!(token_at("cuda", code, 12, "__global__"), Some(Token::String));
		assert_eq!(token_at("cuda", code, 12, "})x"), Some(Token::String));
		assert_eq!(token_at("cuda", code, 12, ";"), Some(Token::Punctuation));
	}

	#[test]
	fn gleam_folds_into_tokens() {
		let code = "//// Module docs.\nimport gleam/io\n/// Adds one.\n@deprecated(\"use \
		            add\")\npub fn inc(by amount: Int, _unused: Int) -> Int {\n\tlet xs = [1, \
		            0x1F]\n\tio.println(\"a\\tb\" <> int.to_string(amount))\n\tamount |> add(to: 1) \
		            // note\n}\npub type Shape { Circle(radius: Float) }\n";
		assert_eq!(token_at("gleam", code, 0, "Module"), Some(Token::DocComment));
		assert_eq!(token_at("gleam", code, 1, "import"), Some(Token::Keyword));
		assert_eq!(token_at("gleam", code, 2, "Adds"), Some(Token::DocComment));
		assert_eq!(token_at("gleam", code, 3, "@deprecated"), Some(Token::Macro));
		assert_eq!(token_at("gleam", code, 3, "use add"), Some(Token::String));
		assert_eq!(token_at("gleam", code, 4, "pub"), Some(Token::Keyword));
		assert_eq!(token_at("gleam", code, 4, "fn"), Some(Token::Keyword));
		assert_eq!(token_at("gleam", code, 4, "inc"), Some(Token::Function));
		assert_eq!(token_at("gleam", code, 4, "by"), Some(Token::Property));
		assert_eq!(token_at("gleam", code, 4, "Int"), Some(Token::Type));
		assert_eq!(token_at("gleam", code, 4, "->"), Some(Token::Operator));
		assert_eq!(token_at("gleam", code, 5, "let"), Some(Token::Keyword));
		assert_eq!(token_at("gleam", code, 5, "0x1F"), Some(Token::Number));
		assert_eq!(token_at("gleam", code, 6, "println"), Some(Token::Function));
		assert_eq!(token_at("gleam", code, 6, "\\t"), Some(Token::Escape));
		assert_eq!(token_at("gleam", code, 6, "<>"), Some(Token::Operator));
		assert_eq!(token_at("gleam", code, 7, "|>"), Some(Token::Operator));
		assert_eq!(token_at("gleam", code, 7, "to:"), Some(Token::Property));
		assert_eq!(token_at("gleam", code, 7, "note"), Some(Token::Comment));
		assert_eq!(token_at("gleam", code, 9, "type"), Some(Token::Keyword));
		assert_eq!(token_at("gleam", code, 9, "Circle"), Some(Token::Type));
		assert_eq!(token_at("gleam", code, 9, "radius"), Some(Token::Property));
	}

	#[test]
	fn tla_folds_into_tokens() {
		let code = concat!(
			"---- MODULE Clock ----\n",
			"EXTENDS Naturals, Sequences\n",
			"VARIABLES hr, log\n",
			"\\* line comment\n",
			"(* outer (* nested *) still comment *)\n",
			"Init == /\\ hr = \\h1F /\\ log = <<>>\n",
			"Tick(n) == IF hr' = \"a\\tb\" THEN Len(log) ELSE r.field + 1..5\n",
			"Rec == [a |-> 1, b |-> TRUE]\n",
			"Spec == Init /\\ [][Next]_vars /\\ WF_vars(Next)\n",
			"<1>2. \\A x \\in Nat : x >= 0\n",
			"====\n",
		);
		assert_eq!(token_at("tla", code, 0, "MODULE"), Some(Token::Keyword));
		assert_eq!(token_at("tla", code, 0, "Clock"), Some(Token::Variable));
		assert_eq!(token_at("tla", code, 1, "EXTENDS"), Some(Token::Keyword));
		assert_eq!(token_at("tla", code, 1, "Sequences"), Some(Token::Variable));
		assert_eq!(token_at("tla", code, 2, "VARIABLES"), Some(Token::Keyword));
		assert_eq!(token_at("tla", code, 2, "hr"), None);
		assert_eq!(token_at("tla", code, 3, "line"), Some(Token::Comment));
		assert_eq!(token_at("tla", code, 4, "still"), Some(Token::Comment));
		assert_eq!(token_at("tla", code, 5, "Init"), Some(Token::Function));
		assert_eq!(token_at("tla", code, 5, "/\\"), Some(Token::Operator));
		assert_eq!(token_at("tla", code, 5, "\\h1F"), Some(Token::Number));
		assert_eq!(token_at("tla", code, 6, "Tick"), Some(Token::Function));
		assert_eq!(token_at("tla", code, 6, "IF"), Some(Token::Keyword));
		assert_eq!(token_at("tla", code, 6, "'"), Some(Token::Operator));
		assert_eq!(token_at("tla", code, 6, "\\t"), Some(Token::Escape));
		assert_eq!(token_at("tla", code, 6, "Len"), Some(Token::Function));
		assert_eq!(token_at("tla", code, 6, "field"), Some(Token::Property));
		assert_eq!(token_at("tla", code, 6, "5"), Some(Token::Number));
		assert_eq!(token_at("tla", code, 7, "a |->"), Some(Token::Property));
		assert_eq!(token_at("tla", code, 7, "TRUE"), Some(Token::Constant));
		assert_eq!(token_at("tla", code, 8, "WF_"), Some(Token::Keyword));
		assert_eq!(token_at("tla", code, 8, "[]"), Some(Token::Operator));
		assert_eq!(token_at("tla", code, 9, "<1>2."), Some(Token::Variable));
		assert_eq!(token_at("tla", code, 9, "\\A"), Some(Token::Operator));
		assert_eq!(token_at("tla", code, 9, "Nat"), Some(Token::Type));
		assert_eq!(token_at("tla", code, 10, "===="), Some(Token::Punctuation));
		// A function's domain is not a record field.
		let func = "F == [x \\in S |-> x]\n";
		assert_eq!(token_at("tla", func, 0, "S |->"), None);
	}

	#[test]
	fn llvm_ir_folds_into_tokens() {
		let code = concat!(
			"; ModuleID = 'a.c'\n",
			"%struct.P = type { i32, [4 x i8] }\n",
			"@.str = private constant [3 x i8] c\"h\\0A\\00\", align 1\n",
			"define dso_local i32 @add(i32 noundef %a, ptr %p) #0 {\n",
			"entry:\n",
			"  %0 = load i32, ptr %p, align 4, !tbaa !5\n",
			"  %call = call i32 (ptr, ...) @printf(ptr @.str, double 1.000000e+00, double \
			 0x3FF0000000000000)\n",
			"  br i1 true, label %entry, label %exit\n",
			"}\n",
			"!5 = !DILocation(line: 3, scope: !4, flags: DIFlagPrototyped)\n",
		);
		assert_eq!(token_at("llvm", code, 0, "ModuleID"), Some(Token::Comment));
		assert_eq!(token_at("llvm", code, 1, "%struct.P"), Some(Token::Type));
		assert_eq!(token_at("llvm", code, 1, "type"), Some(Token::Keyword));
		assert_eq!(token_at("llvm", code, 1, "i32"), Some(Token::Type));
		assert_eq!(token_at("llvm", code, 1, "4"), Some(Token::Number));
		assert_eq!(token_at("llvm", code, 1, "x i8"), Some(Token::Operator));
		assert_eq!(token_at("llvm", code, 2, "@.str"), Some(Token::Variable));
		assert_eq!(token_at("llvm", code, 2, "private"), Some(Token::Keyword));
		assert_eq!(token_at("llvm", code, 2, "c\"h"), Some(Token::String));
		assert_eq!(token_at("llvm", code, 2, "\\0A"), Some(Token::Escape));
		assert_eq!(token_at("llvm", code, 3, "define"), Some(Token::Keyword));
		assert_eq!(token_at("llvm", code, 3, "@add"), Some(Token::Function));
		assert_eq!(token_at("llvm", code, 3, "%a"), Some(Token::Variable));
		assert_eq!(token_at("llvm", code, 3, "ptr"), Some(Token::Type));
		assert_eq!(token_at("llvm", code, 3, "#0"), Some(Token::Macro));
		// A block's label is a name, where a metadata field (`line:`) is a key.
		assert_eq!(token_at("llvm", code, 4, "entry"), Some(Token::Variable));
		assert_eq!(token_at("llvm", code, 5, "%0"), Some(Token::Variable));
		assert_eq!(token_at("llvm", code, 5, "="), Some(Token::Operator));
		assert_eq!(token_at("llvm", code, 5, "load"), Some(Token::Keyword));
		assert_eq!(token_at("llvm", code, 5, "4,"), Some(Token::Number));
		assert_eq!(token_at("llvm", code, 5, "!tbaa"), Some(Token::Macro));
		assert_eq!(token_at("llvm", code, 6, "..."), Some(Token::Punctuation));
		assert_eq!(token_at("llvm", code, 6, "@printf"), Some(Token::Function));
		assert_eq!(token_at("llvm", code, 6, "1.000000e+00"), Some(Token::Number));
		assert_eq!(token_at("llvm", code, 6, "0x3FF"), Some(Token::Number));
		assert_eq!(token_at("llvm", code, 7, "true"), Some(Token::Constant));
		assert_eq!(token_at("llvm", code, 7, "label"), Some(Token::Type));
		assert_eq!(token_at("llvm", code, 9, "!DILocation"), Some(Token::Type));
		assert_eq!(token_at("llvm", code, 9, "line"), Some(Token::Property));
		assert_eq!(token_at("llvm", code, 9, "3"), Some(Token::Number));
		assert_eq!(token_at("llvm", code, 9, "!4"), Some(Token::Macro));
		assert_eq!(token_at("llvm", code, 9, "DIFlagPrototyped"), Some(Token::Constant));
	}

	/// nvcc's output: a statement continued by its trailing comma and a
	/// `call.uni` spread over lines keep their operands' colors, and a
	/// missing `;` ends the instruction with its line.
	#[test]
	fn ptx_folds_into_tokens() {
		let code = concat!(
			".version 8.4\n",
			".target sm_90a, texmode_independent\n",
			".extern .func (.param .b32 func_retval0) vprintf\n",
			".global .align 4 .f32 scale = 0f3F800000;\n",
			".visible .entry _Z5scalePfi(\n",
			"\t.param .u64 _Z5scalePfi_param_0,\n",
			"\t.param .u32 _Z5scalePfi_param_1\n",
			")\n",
			"{\n",
			"\t.reg .pred \t%p<2>;\n",
			"\tld.param.u64 \t%rd1, [_Z5scalePfi_param_0];\n",
			"\tmov.u32 \t%r1, %tid.x; // lane\n",
			"\tsetp.ge.s32 \t%p1, %r1, 0x20;\n",
			"\t@!%p1 bra.uni \t$L__BB0_2;\n",
			"\tcp.async.bulk.shared::cluster.global [%r2], [%rd1+16], 128;\n",
			"\tcall.uni (retval0), \n",
			"\tvprintf, \n",
			"\t(\n",
			"\tparam0\n",
			"\t);\n",
			"$L__BB0_2:\n",
			"\tmov.u32 %r3, 1 /* no semicolon */\n",
			"\tret;\n",
			"\t@p add.s32 j, j, 1;\n",
			"\t@!p bra L1;\n",
			"}\n",
		);
		let ptx = |line, needle| token_at("ptx", code, line, needle);
		assert_eq!(ptx(0, ".version"), Some(Token::Macro));
		assert_eq!(ptx(0, "8.4"), Some(Token::Number));
		assert_eq!(ptx(1, "sm_90a"), Some(Token::Constant));
		assert_eq!(ptx(1, "texmode"), Some(Token::Constant));
		assert_eq!(ptx(2, ".func"), Some(Token::Macro));
		assert_eq!(ptx(2, ".b32"), Some(Token::Type));
		assert_eq!(ptx(2, "func_retval0"), Some(Token::Variable));
		assert_eq!(ptx(2, "vprintf"), Some(Token::Function));
		assert_eq!(ptx(3, "4"), Some(Token::Number));
		assert_eq!(ptx(3, ".f32"), Some(Token::Type));
		assert_eq!(ptx(3, "scale"), Some(Token::Variable));
		assert_eq!(ptx(3, "="), Some(Token::Operator));
		assert_eq!(ptx(3, "0f3F800000"), Some(Token::Number));
		assert_eq!(ptx(4, ".entry"), Some(Token::Macro));
		assert_eq!(ptx(4, "_Z5scalePfi"), Some(Token::Function));
		assert_eq!(ptx(5, ".param"), Some(Token::Macro));
		assert_eq!(ptx(5, ".u64"), Some(Token::Type));
		assert_eq!(ptx(5, "_Z5scalePfi_param_0"), Some(Token::Variable));
		// Carried over by the comma: still a declaration, not an instruction.
		assert_eq!(ptx(6, ".param"), Some(Token::Macro));
		assert_eq!(ptx(6, "_Z5scalePfi_param_1"), Some(Token::Variable));
		assert_eq!(ptx(9, ".pred"), Some(Token::Type));
		assert_eq!(ptx(9, "%p"), Some(Token::Variable));
		assert_eq!(ptx(9, "<"), Some(Token::Punctuation));
		assert_eq!(ptx(9, "2"), Some(Token::Number));
		assert_eq!(ptx(10, "ld.param.u64"), Some(Token::Keyword));
		assert_eq!(ptx(10, "%rd1"), Some(Token::Variable));
		assert_eq!(ptx(10, "["), Some(Token::Punctuation));
		assert_eq!(ptx(10, "_Z5scalePfi_param_0"), Some(Token::Variable));
		assert_eq!(ptx(11, "mov.u32"), Some(Token::Keyword));
		assert_eq!(ptx(11, "%tid"), Some(Token::Constant));
		assert_eq!(ptx(11, ".x"), Some(Token::Constant));
		assert_eq!(ptx(11, "lane"), Some(Token::Comment));
		assert_eq!(ptx(12, "0x20"), Some(Token::Number));
		assert_eq!(ptx(13, "@!"), Some(Token::Operator));
		assert_eq!(ptx(13, "%p1"), Some(Token::Variable));
		assert_eq!(ptx(13, "bra.uni"), Some(Token::Keyword));
		assert_eq!(ptx(13, "$L__BB0_2"), Some(Token::Function));
		assert_eq!(ptx(14, "cluster"), Some(Token::Keyword));
		assert_eq!(ptx(14, "+"), Some(Token::Operator));
		assert_eq!(ptx(14, "16"), Some(Token::Number));
		assert_eq!(ptx(15, "call.uni"), Some(Token::Keyword));
		assert_eq!(ptx(15, "retval0"), Some(Token::Variable));
		// The callee and arguments on the call's later lines.
		assert_eq!(ptx(16, "vprintf"), Some(Token::Function));
		assert_eq!(ptx(18, "param0"), Some(Token::Variable));
		assert_eq!(ptx(19, ";"), Some(Token::Punctuation));
		assert_eq!(ptx(20, "$L__BB0_2"), Some(Token::Function));
		assert_eq!(ptx(21, "no semicolon"), Some(Token::Comment));
		assert_eq!(ptx(22, "ret"), Some(Token::Keyword));
		// A predicate named without `%` guards the instruction after it.
		assert_eq!(ptx(23, "@"), Some(Token::Operator));
		assert_eq!(ptx(23, "p"), Some(Token::Variable));
		assert_eq!(ptx(23, "add.s32"), Some(Token::Keyword));
		assert_eq!(ptx(23, "j"), Some(Token::Variable));
		assert_eq!(ptx(24, "@!"), Some(Token::Operator));
		assert_eq!(ptx(24, "p"), Some(Token::Variable));
		assert_eq!(ptx(24, "bra"), Some(Token::Keyword));
		assert_eq!(ptx(24, "L1"), Some(Token::Function));
	}

	/// AT&T (compiler output), Intel and NASM syntax in one grammar.
	#[test]
	fn x86_assembly_folds_into_tokens() {
		let code = concat!(
			"\t.globl\tmain                    # -- Begin function main\n",
			"main:                                   # @main\n",
			"\tpushq\t%rbp\n",
			"\tmovl\t$0, -4(%rbp)\n",
			"\tleaq\t.L.str(%rip), %rdi\n",
			"\tcall\tprintf@PLT\n",
			"\tjne\t.LBB0_2\n",
			"\tmov\tdword ptr [rbp - 8], 0x1F ; intel\n",
			"\tlock xadd\tqword ptr [rax], rcx\n",
			"msg\tdb\t\"hi\\n\", 10, 0FFh\n",
			"section .text\n",
			"#include <asm/unistd.h>\n",
			"\tvmovaps\tzmm1{k1}{z}, zmm2\n",
		);
		let x86 = |line, needle| token_at("x86asm", code, line, needle);
		assert_eq!(x86(0, ".globl"), Some(Token::Macro));
		assert_eq!(x86(0, "main"), Some(Token::Variable));
		assert_eq!(x86(0, "Begin"), Some(Token::Comment));
		assert_eq!(x86(1, "main"), Some(Token::Function));
		assert_eq!(x86(1, "@main"), Some(Token::Comment));
		assert_eq!(x86(2, "pushq"), Some(Token::Keyword));
		assert_eq!(x86(2, "%rbp"), Some(Token::Constant));
		assert_eq!(x86(3, "$0"), Some(Token::Number));
		assert_eq!(x86(3, "4("), Some(Token::Number));
		assert_eq!(x86(3, "("), Some(Token::Punctuation));
		assert_eq!(x86(3, "%rbp"), Some(Token::Constant));
		assert_eq!(x86(4, ".L.str"), Some(Token::Variable));
		assert_eq!(x86(4, "%rip"), Some(Token::Constant));
		assert_eq!(x86(5, "call"), Some(Token::Keyword));
		assert_eq!(x86(5, "printf"), Some(Token::Function));
		assert_eq!(x86(5, "@PLT"), Some(Token::Keyword));
		assert_eq!(x86(6, "jne"), Some(Token::Keyword));
		assert_eq!(x86(6, ".LBB0_2"), Some(Token::Function));
		assert_eq!(x86(7, "dword"), Some(Token::Type));
		assert_eq!(x86(7, "ptr"), Some(Token::Keyword));
		assert_eq!(x86(7, "rbp"), Some(Token::Constant));
		assert_eq!(x86(7, "-"), Some(Token::Operator));
		assert_eq!(x86(7, "0x1F"), Some(Token::Number));
		assert_eq!(x86(7, "intel"), Some(Token::Comment));
		assert_eq!(x86(8, "lock"), Some(Token::Keyword));
		assert_eq!(x86(8, "xadd"), Some(Token::Keyword));
		assert_eq!(x86(8, "rcx"), Some(Token::Constant));
		// NASM data: a label without a colon, then its definition.
		assert_eq!(x86(9, "msg"), Some(Token::Function));
		assert_eq!(x86(9, "db"), Some(Token::Macro));
		assert_eq!(x86(9, "hi"), Some(Token::String));
		assert_eq!(x86(9, "\\n"), Some(Token::Escape));
		assert_eq!(x86(9, "0FFh"), Some(Token::Number));
		assert_eq!(x86(10, "section"), Some(Token::Macro));
		assert_eq!(x86(10, ".text"), Some(Token::Variable));
		assert_eq!(x86(11, "#include"), Some(Token::Keyword));
		assert_eq!(x86(11, "asm/unistd"), Some(Token::String));
		assert_eq!(x86(12, "zmm1"), Some(Token::Constant));
		assert_eq!(x86(12, "k1"), Some(Token::Constant));
		assert_eq!(x86(12, "zmm2"), Some(Token::Constant));
	}

	/// Apple (clang) and GNU syntax in one grammar; `#` is an immediate
	/// inside a statement and a comment at its start.
	#[test]
	fn arm64_assembly_folds_into_tokens() {
		let code = concat!(
			"\t.globl\t_main                           ; -- Begin function main\n",
			"_main:                                  ; @main\n",
			"\tstp\tx29, x30, [sp, #-16]!\n",
			"\tadrp\tx0, l_.str@PAGE\n",
			"\tadd\tx0, x0, :lo12:.L.str\n",
			"\tbl\t_printf\n",
			"\tb.ne\tLBB0_2\n",
			"\tcbz\tw8, LBB0_3\n",
			"\tcsel\tw0, w8, wzr, lt\n",
			"\tld1\t{v0.16b, v1.16b}, [x1], #32\n",
			"\tadd\tx0, x1, w2, uxtw #2 // scaled\n",
			"\tmrs\tx8, TPIDR_EL0\n",
			"#APP\n",
			"#include <asm/assembler.h>\n",
			"\tfmov\td0, #1.5\n",
			"SYM_FUNC_START(memcpy)\n",
			"\tb.ge\t1b\n",
		);
		let arm = |line, needle| token_at("arm64", code, line, needle);
		assert_eq!(arm(0, ".globl"), Some(Token::Macro));
		assert_eq!(arm(0, "_main"), Some(Token::Variable));
		assert_eq!(arm(0, "Begin"), Some(Token::Comment));
		assert_eq!(arm(1, "_main"), Some(Token::Function));
		assert_eq!(arm(1, "@main"), Some(Token::Comment));
		assert_eq!(arm(2, "stp"), Some(Token::Keyword));
		assert_eq!(arm(2, "x29"), Some(Token::Constant));
		assert_eq!(arm(2, "sp"), Some(Token::Constant));
		assert_eq!(arm(2, "["), Some(Token::Punctuation));
		assert_eq!(arm(2, "#-16"), Some(Token::Number));
		assert_eq!(arm(2, "!"), Some(Token::Operator));
		assert_eq!(arm(3, "l_.str"), Some(Token::Variable));
		assert_eq!(arm(3, "@PAGE"), Some(Token::Keyword));
		assert_eq!(arm(4, ":lo12:"), Some(Token::Keyword));
		assert_eq!(arm(4, ".L.str"), Some(Token::Variable));
		assert_eq!(arm(5, "bl"), Some(Token::Keyword));
		assert_eq!(arm(5, "_printf"), Some(Token::Function));
		assert_eq!(arm(6, "b.ne"), Some(Token::Keyword));
		assert_eq!(arm(6, "ne"), Some(Token::Keyword));
		assert_eq!(arm(6, "LBB0_2"), Some(Token::Function));
		assert_eq!(arm(7, "w8"), Some(Token::Constant));
		assert_eq!(arm(7, "LBB0_3"), Some(Token::Function));
		assert_eq!(arm(8, "csel"), Some(Token::Keyword));
		assert_eq!(arm(8, "wzr"), Some(Token::Constant));
		assert_eq!(arm(8, "lt"), Some(Token::Constant));
		assert_eq!(arm(9, "{"), Some(Token::Punctuation));
		assert_eq!(arm(9, "v0.16b"), Some(Token::Constant));
		assert_eq!(arm(9, "#32"), Some(Token::Number));
		assert_eq!(arm(10, "uxtw"), Some(Token::Operator));
		assert_eq!(arm(10, "#2"), Some(Token::Number));
		assert_eq!(arm(10, "scaled"), Some(Token::Comment));
		assert_eq!(arm(11, "TPIDR_EL0"), Some(Token::Constant));
		assert_eq!(arm(12, "APP"), Some(Token::Comment));
		assert_eq!(arm(13, "#include"), Some(Token::Keyword));
		assert_eq!(arm(14, "d0"), Some(Token::Constant));
		assert_eq!(arm(14, "#1.5"), Some(Token::Number));
		assert_eq!(arm(15, "SYM_FUNC_START"), Some(Token::Keyword));
		assert_eq!(arm(15, "memcpy"), Some(Token::Variable));
		assert_eq!(arm(16, "1b"), Some(Token::Function));
	}

	/// With the JavaScript grammar, TS type annotations corrupted parser
	/// state and a later template literal painted the rest of the file as a
	/// string.
	#[test]
	fn typescript_template_literal_does_not_leak_string_state() {
		let code = "function icons(): Record<\"close\" | \"hunk\", string> {\n\treturn \
		            {};\n}\nfunction chip(label: string): string {\n\tconst text = ` ${label} \
		            `;\n\treturn text;\n}\nconst zzz = 1;\n";
		let last = code.lines().count() - 1;
		assert_eq!(token_at("ts", code, last, "const"), Some(Token::Keyword));
		assert_eq!(token_at("ts", code, last, "1"), Some(Token::Number));
	}

	/// `.astro` needs its own grammar: HTML treats the `---` TypeScript
	/// frontmatter as plain text.
	#[test]
	fn highlights_astro_vendored_syntax() {
		let code = "---\nimport { Menu } from '@lucide/astro';\nconst locale = \
		            localeOf(path);\n---\n\n<a class=\"nav\">{locale === 'tr' ? 'EN' : 'TR'}</a>\n";
		assert_eq!(token_at("astro", code, 1, "import"), Some(Token::Keyword));
		assert_eq!(token_at("astro", code, 1, "@lucide"), Some(Token::String));
		assert_eq!(token_at("astro", code, 2, "localeOf"), Some(Token::Function));
		assert_eq!(token_at("astro", code, 5, "a "), Some(Token::Tag));
		assert_eq!(token_at("astro", code, 5, "class"), Some(Token::Property));
		assert_eq!(token_at("astro", code, 5, "tr"), Some(Token::String));
	}

	/// The scopes over the first byte of `needle` on line `line` of `code`
	/// parsed as `lang`, outermost first.
	fn scopes_at(lang: &str, code: &str, line: usize, needle: &str) -> Vec<String> {
		let Parser { lang, mut parse, mut stack } = lookup(lang).expect("a grammar").fresh();
		for (n, text) in LinesWithEndings::from(code).enumerate() {
			let ops = parse
				.parse_line(text, &lang.set.set)
				.expect("the line parses");
			let at = if n == line {
				text
					.find(needle)
					.unwrap_or_else(|| panic!("{needle:?} in {text:?}"))
			} else {
				usize::MAX
			};
			for (_, op) in ops.iter().take_while(|(pos, _)| *pos <= at) {
				stack.apply(op).expect("a well-formed scope op");
			}
			if n == line {
				return stack.as_slice().iter().map(|s| s.build_string()).collect();
			}
		}
		panic!("no line {line} in {code:?}");
	}

	/// Blade reads as VS Code's Blade support does: PHP inside directives'
	/// parentheses, echoes and `@php` blocks; HTML around them; escapes,
	/// email addresses, Alpine attributes and `@verbatim` left alone.
	#[test]
	fn highlights_blade_vendored_syntax() {
		let code = "@if($a) {{ $b }} @endif\n@php $c = 1; @endphp\n{{-- note --}}\n<a href=\"{{ \
		            $url }}\" @click=\"go\">me@example.com @{{ raw }}</a>\n@verbatim {{ $no }} \
		            @endverbatim\n";
		let php = |line: usize, needle: &str| {
			let scopes = scopes_at("blade", code, line, needle);
			assert!(scopes.iter().any(|s| s.starts_with("source.php")), "{needle}: {scopes:?}");
			let php = |s: &String| s.rsplit_once('.').is_some_and(|(_, last)| last == "php");
			assert!(scopes.last().is_some_and(php), "{needle}: {scopes:?}");
		};
		php(0, "$a");
		php(0, "$b");
		php(1, "$c");
		php(3, "$url");
		let comment = scopes_at("blade", code, 2, "note");
		assert!(comment.iter().any(|s| s == "comment.block.blade"), "{comment:?}");
		assert_eq!(token_at("blade", code, 0, "if"), Some(Token::Keyword));
		assert_eq!(token_at("blade", code, 0, "b }}"), Some(Token::Variable));
		assert_eq!(token_at("blade", code, 0, "endif"), Some(Token::Keyword));
		assert_eq!(token_at("blade", code, 1, "php"), Some(Token::Keyword));
		assert_eq!(token_at("blade", code, 1, "c ="), Some(Token::Variable));
		assert_eq!(token_at("blade", code, 1, "endphp"), Some(Token::Keyword));
		assert_eq!(token_at("blade", code, 2, "note"), Some(Token::Comment));
		assert_eq!(token_at("blade", code, 3, "a "), Some(Token::Tag));
		assert_ne!(token_at("blade", code, 3, "click"), Some(Token::Keyword));
		assert_ne!(token_at("blade", code, 3, "example"), Some(Token::Keyword));
		assert_eq!(token_at("blade", code, 3, "raw"), None);
		assert_eq!(token_at("blade", code, 4, "verbatim"), Some(Token::Keyword));
		assert_eq!(token_at("blade", code, 4, "no }}"), None);
	}

	/// syntect's bundled Rust grammar opened a generic at `<` after `=>`,
	/// and a `"` inside it popped the generic while eating the quote, so
	/// `ui!` markup inverted string state for the rest of the file.
	#[test]
	fn rust_macro_markup_does_not_leak_string_state() {
		let code =
			"fn f() {\n\tui!(ui, parent => <span class=\"who\">{by}</span>);\n\tlet x = 1;\n}\n";
		assert_eq!(token_at("rust", code, 1, "who"), Some(Token::String));
		assert_eq!(token_at("rust", code, 2, "let"), Some(Token::Keyword));
		assert_eq!(token_at("rust", code, 2, "1"), Some(Token::Number));
	}

	/// Rust's `identifier` bound its `\b` to one alternative only, so the
	/// `impl … for` lookahead could split a long type name every way it can
	/// and ran out Oniguruma's retry limit (46 ms a line), which fails the
	/// match: the line colored unlike the same line with a short name.
	#[test]
	fn rust_impl_for_survives_long_type_names() {
		let long = "impl Dispatch<ZwpLinuxBufferParamsV1, BufferData> for State {}\n";
		let short = "impl Dispatch<Zwp, BufferData> for State {}\n";
		for word in ["Dispatch", "BufferData", "for", "State"] {
			assert_eq!(token_at("rust", long, 0, word), token_at("rust", short, 0, word), "{word}");
		}
	}

	/// bat's Markdown repeated a repeating element in its table and emphasis
	/// lookaheads (`(?:x+)+`): a line of many code spans backtracked into
	/// Oniguruma's retry limit (40 to 70 ms a line), which fails the match,
	/// so a table row read as a paragraph.
	#[test]
	fn markdown_table_row_survives_many_code_spans() {
		let code = "Env: `OLLAMA_HOST`, `SKETCH`, `MODELS` (csv), `STRATEGIES` (`ground`|`svg`), \
		            `MAXTOK`, `TEMP`, `NUM_CTX`, `THINK`.\n";
		assert_eq!(token_at("md", code, 0, "|"), Some(Token::Punctuation));
	}

	#[test]
	fn rust_richer_categories() {
		let code = "/// Docs\n#[derive(Debug)]\nstruct S { field: u8 }\nfn f() -> Option<u8> { let \
		            t = true; println!(\"a\\n{t}\"); None }\n";
		assert_eq!(token_at("rust", code, 0, "Docs"), Some(Token::DocComment));
		assert_eq!(token_at("rust", code, 1, "derive"), Some(Token::Macro));
		assert_eq!(token_at("rust", code, 1, "#"), Some(Token::Punctuation));
		assert_eq!(token_at("rust", code, 2, "field"), Some(Token::Property));
		assert_eq!(token_at("rust", code, 3, "Option"), Some(Token::Type));
		assert_eq!(token_at("rust", code, 3, "true"), Some(Token::Constant));
		assert_eq!(token_at("rust", code, 3, "println"), Some(Token::Macro));
		assert_eq!(token_at("rust", code, 3, "a\\n"), Some(Token::String));
		assert_eq!(token_at("rust", code, 3, "\\n"), Some(Token::Escape));
		assert_eq!(token_at("rust", code, 3, "{t}"), Some(Token::Escape));
		assert_eq!(token_at("rust", code, 3, "None"), Some(Token::Constant));
	}

	#[test]
	fn typescript_richer_categories() {
		let code = "/** Doc. */\n@sealed\nclass A {}\nconst o = { key: \"a\\tb\", on: true, off: \
		            null };\no.key;\nenum E { Red }\n";
		assert_eq!(token_at("ts", code, 0, "Doc"), Some(Token::DocComment));
		assert_eq!(token_at("ts", code, 1, "@"), Some(Token::Punctuation));
		assert_eq!(token_at("ts", code, 1, "sealed"), Some(Token::Macro));
		assert_eq!(token_at("ts", code, 3, "key"), Some(Token::Property));
		assert_eq!(token_at("ts", code, 3, "\\t"), Some(Token::Escape));
		assert_eq!(token_at("ts", code, 3, "true"), Some(Token::Constant));
		assert_eq!(token_at("ts", code, 3, "null"), Some(Token::Constant));
		assert_eq!(token_at("ts", code, 4, "key"), Some(Token::Property));
		assert_eq!(token_at("ts", code, 5, "Red"), Some(Token::Constant));
	}

	#[test]
	fn markup_richer_categories() {
		let html = "<div id=\"main\">&amp; hi</div>\n";
		assert_eq!(token_at("html", html, 0, "div"), Some(Token::Tag));
		assert_eq!(token_at("html", html, 0, "id"), Some(Token::Property));
		assert_eq!(token_at("html", html, 0, "main"), Some(Token::String));
		assert_eq!(token_at("html", html, 0, "amp"), Some(Token::Escape));
		let md = "# Title\nSee [docs](https://x.y) and `code`.\n";
		assert_eq!(token_at("markdown", md, 0, "#"), Some(Token::Heading));
		assert_eq!(token_at("markdown", md, 0, "Title"), Some(Token::Heading));
		assert_eq!(token_at("markdown", md, 1, "See"), None);
		assert_eq!(token_at("markdown", md, 1, "docs"), Some(Token::Link));
		assert_eq!(token_at("markdown", md, 1, "https"), Some(Token::Link));
		assert_eq!(token_at("markdown", md, 1, "code"), Some(Token::String));
	}

	#[test]
	fn python_go_json_richer_categories() {
		let py = "@dataclass\nclass A:\n    \"\"\"Doc.\"\"\"\n    x = None\n";
		assert_eq!(token_at("python", py, 0, "dataclass"), Some(Token::Macro));
		assert_eq!(token_at("python", py, 2, "Doc"), Some(Token::DocComment));
		assert_eq!(token_at("python", py, 3, "None"), Some(Token::Constant));
		let go = "package main\nvar s = \"a\\n\"\nvar p = nil\n";
		assert_eq!(token_at("go", go, 1, "\\n"), Some(Token::Escape));
		assert_eq!(token_at("go", go, 2, "nil"), Some(Token::Constant));
		let json = "{\"a\": true, \"b\": \"x\\ty\"}\n";
		assert_eq!(token_at("json", json, 0, "true"), Some(Token::Constant));
		assert_eq!(token_at("json", json, 0, "\\t"), Some(Token::Escape));
	}
}
