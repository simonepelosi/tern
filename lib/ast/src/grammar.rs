//! Where each language's tree-sitter grammar comes from, plus the on-demand
//! WebAssembly grammar downloader targeting `stencil-hq/wasm-grammars`.
//!
//! Core languages link their grammar into the binary ([`crate::parsers`]).
//! Less common languages are compiled to `.wasm` by
//! <https://github.com/stencil-hq/wasm-grammars> and published as `<file>.zst`
//! assets of release [`crate::wasm_grammars::RELEASE`]. The host sets the cache
//! directory with [`set_grammar_dir`]; [`download_grammar`] fetches,
//! decompresses, verifies SHA-256 and byte length, and atomically installs the
//! `.wasm` into `<dir>/<file>`.
//!
//! Only lexing runs in WebAssembly: tree-sitter copies parse tables into native
//! memory, so the resulting trees are ordinary native trees. A parser needs a
//! `WasmStore` to run a wasm grammar; [`parse`] and [`parse_rope`] keep one per
//! thread and replace it after [`WASM_STORE_BYTE_BUDGET`] bytes.

#[cfg(desktop)]
use std::cell::RefCell;
use std::path::PathBuf;
#[cfg(native)]
use std::sync::{LazyLock, OnceLock};

#[cfg(native)]
use parking_lot::Mutex;
use parking_lot::RwLock;
#[cfg(native)]
use stencil_textbuf::Rope;
use thiserror::Error;
#[cfg(native)]
use tree_sitter::{Language, Parser, Tree};
#[cfg(desktop)]
use tree_sitter::{WasmStore, wasmtime::Engine};

/// Default base URL hosting `stencil-hq/wasm-grammars` release assets.
pub const DEFAULT_GRAMMARS_URL: &str =
	"https://github.com/stencil-hq/wasm-grammars/releases/download";

/// Source bytes a thread's wasm store may parse before being replaced.
///
/// Reusing one store per thread indefinitely grows wasmtime's function table
/// registry per byte of lexed source; rotating past this budget bounds each
/// thread's store memory.
#[cfg(desktop)]
const WASM_STORE_BYTE_BUDGET: usize = 4 << 20;

/// Download timeout for a single compressed grammar asset.
#[cfg(native)]
const DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Backoff after a failed download so offline sessions do not hammer the
/// network on every open file.
#[cfg(native)]
const RETRY_AFTER_FAILURE: std::time::Duration = std::time::Duration::from_mins(5);

/// Where a language's grammar comes from.
#[cfg(native)]
#[derive(Clone, Copy, Debug)]
pub enum GrammarSource {
	/// Linked directly into the binary.
	Native(fn() -> Language),
	/// Downloaded on demand as WebAssembly.
	Wasm(&'static WasmGrammar),
}

#[cfg(native)]
impl GrammarSource {
	/// Loads and returns the tree-sitter [`Language`].
	pub fn load(self) -> Result<Language, GrammarError> {
		match self {
			Self::Native(language) => Ok(language()),
			Self::Wasm(grammar) => grammar.load(),
		}
	}
}

/// A grammar published as a WebAssembly module by `stencil-hq/wasm-grammars`.
#[derive(Debug)]
pub struct WasmGrammar {
	/// Canonical lowercase language name.
	pub language: &'static str,
	/// Export symbol name (`tree_sitter_<symbol>`).
	pub symbol:   &'static str,
	/// File name in the grammar directory; the release asset is `<file>.zst`.
	pub file:     &'static str,
	/// Lowercase hex SHA-256 of the decompressed `.wasm` module.
	pub sha256:   &'static str,
	/// Exact byte size of the decompressed `.wasm` module.
	pub size:     u64,
	#[cfg(native)]
	loaded:       OnceLock<Language>,
}

/// Why a grammar could not be loaded or downloaded.
#[derive(Debug, Error)]
pub enum GrammarError {
	/// No grammar directory is set, or the `.wasm` module is not installed yet.
	#[error("the {language} grammar is not installed")]
	NotInstalled {
		/// Canonical language name.
		language: &'static str,
	},
	/// The `.wasm` module could not be read, compiled, or verified.
	#[error("the {language} grammar is invalid: {reason}")]
	Invalid {
		/// Canonical language name.
		language: &'static str,
		/// Failure details.
		reason:   String,
	},
	/// Tree-sitter rejected the language or failed to configure the parser.
	#[error("tree-sitter parser error: {0}")]
	Parser(String),
	/// No grammar directory has been configured with [`set_grammar_dir`].
	#[error("no grammar cache directory configured")]
	NoGrammarDir,
	/// Downloading the `.wasm.zst` asset failed.
	#[error("downloading {language} grammar failed: {reason}")]
	Download {
		/// Canonical language name.
		language: &'static str,
		/// Failure details.
		reason:   String,
	},
	/// Decompressing the `.zst` frame failed.
	#[error("decompressing {language} grammar failed: {reason}")]
	Decompress {
		/// Canonical language name.
		language: &'static str,
		/// Failure details.
		reason:   String,
	},
	/// The decompressed module failed size or SHA-256 verification.
	#[error("verifying {language} grammar failed: {reason}")]
	Integrity {
		/// Canonical language name.
		language: &'static str,
		/// Failure details.
		reason:   String,
	},
	/// Writing the installed module to disk failed.
	#[error("saving {language} grammar failed: {reason}")]
	Io {
		/// Canonical language name.
		language: &'static str,
		/// Failure details.
		reason:   String,
	},
	/// A recent download for this grammar failed and is still in backoff.
	#[error("the {language} grammar download is in backoff after a recent failure")]
	Backoff {
		/// Canonical language name.
		language: &'static str,
	},
}

#[cfg(desktop)]
static ENGINE: LazyLock<Engine> = LazyLock::new(|| {
	#[cfg(target_os = "macos")]
	{
		// Wasmtime's native backend does not use MAP_JIT, so macOS can kill
		// a hardened process when the grammar first runs.
		let mut config = wasmtime::Config::new();
		config
			.target("pulley64")
			.expect("valid Wasmtime interpreter target");
		Engine::new(&config).expect("initialize the Wasmtime interpreter")
	}
	#[cfg(not(target_os = "macos"))]
	Engine::default()
});

static GRAMMAR_DIR: RwLock<Option<PathBuf>> = RwLock::new(None);

#[cfg(native)]
static LOAD_LOCK: Mutex<()> = Mutex::new(());

#[cfg(native)]
static DOWNLOAD_STATE: LazyLock<Mutex<DownloadState>> =
	LazyLock::new(|| Mutex::new(DownloadState::default()));

#[cfg(native)]
#[derive(Default)]
struct DownloadState {
	inflight:  stencil_hash::HashSet<&'static str>,
	failed_at: stencil_hash::HashMap<&'static str, web_time::Instant>,
}

/// A wasm-capable parser and the source bytes its store has parsed so far.
#[cfg(desktop)]
struct WasmParser {
	parser: Parser,
	parsed: usize,
}

#[cfg(desktop)]
thread_local! {
	static WASM_PARSER: RefCell<Option<WasmParser>> = const { RefCell::new(None) };
}

/// Sets the directory downloaded wasm grammars are stored in (`<dir>/<file>`).
pub fn set_grammar_dir(dir: PathBuf) {
	*GRAMMAR_DIR.write() = Some(dir);
}

/// The configured grammar cache directory, if any.
pub fn grammar_dir() -> Option<PathBuf> {
	GRAMMAR_DIR.read().clone()
}

fn module_path(file: &str) -> Option<PathBuf> {
	let dir = GRAMMAR_DIR.read();
	Some(dir.as_ref()?.join(file)).filter(|path| path.is_file())
}

impl WasmGrammar {
	/// Describes a published module in the pinned manifest.
	pub const fn new(
		language: &'static str,
		symbol: &'static str,
		file: &'static str,
		sha256: &'static str,
		size: u64,
	) -> Self {
		Self {
			language,
			symbol,
			file,
			sha256,
			size,
			#[cfg(native)]
			loaded: OnceLock::new(),
		}
	}

	/// The download URL for this grammar under `base_url` (or
	/// [`DEFAULT_GRAMMARS_URL`] when `None`).
	pub fn asset_url(&self, base_url: Option<&str>) -> String {
		let base = base_url
			.map(str::trim)
			.filter(|s| !s.is_empty())
			.unwrap_or(DEFAULT_GRAMMARS_URL)
			.trim_end_matches('/');
		format!("{base}/{}/{}.zst", crate::wasm_grammars::RELEASE, self.file)
	}

	/// Whether this grammar is already loaded or present in the grammar
	/// directory.
	pub fn is_installed(&self) -> bool {
		#[cfg(native)]
		if self.loaded.get().is_some() {
			return true;
		}
		module_path(self.file).is_some()
	}

	/// Loads the grammar's [`Language`], compiling its `.wasm` module on first
	/// use.
	#[cfg(native)]
	pub fn load(&self) -> Result<Language, GrammarError> {
		if let Some(language) = self.loaded.get() {
			return Ok(language.clone());
		}
		let _guard = LOAD_LOCK.lock();
		if let Some(language) = self.loaded.get() {
			return Ok(language.clone());
		}
		let path =
			module_path(self.file).ok_or(GrammarError::NotInstalled { language: self.language })?;
		let bytes = std::fs::read(&path).map_err(|err| GrammarError::Invalid {
			language: self.language,
			reason:   format!("reading {}: {err}", path.display()),
		})?;
		let language = self.compile(&bytes)?;
		Ok(self.loaded.get_or_init(|| language).clone())
	}

	/// Compiles `bytes` as this grammar's `.wasm` module into a [`Language`].
	#[cfg(native)]
	fn compile(&self, bytes: &[u8]) -> Result<Language, GrammarError> {
		let invalid = |reason: String| GrammarError::Invalid { language: self.language, reason };
		#[cfg(desktop)]
		{
			let mut store = WasmStore::new(&ENGINE).map_err(|err| invalid(err.to_string()))?;
			store
				.load_language(self.symbol, bytes)
				.map_err(|err| invalid(err.to_string()))
		}
		#[cfg(not(desktop))]
		{
			let _ = bytes;
			Err(invalid("wasm grammars require a desktop build".to_owned()))
		}
	}

	/// Registers a pre-built [`Language`] for this grammar (useful in tests).
	#[cfg(native)]
	pub fn register(&self, language: Language) -> bool {
		self.loaded.set(language).is_ok()
	}
}

/// Verifies that `wasm` matches `grammar`'s pinned byte size and SHA-256 hash.
#[cfg(native)]
pub fn verify_wasm_bytes(grammar: &WasmGrammar, wasm: &[u8]) -> Result<(), GrammarError> {
	use sha2::{Digest, Sha256};

	let len = wasm.len() as u64;
	if len != grammar.size {
		return Err(GrammarError::Integrity {
			language: grammar.language,
			reason:   format!("{}: expected {} bytes, got {len}", grammar.file, grammar.size),
		});
	}
	let digest = stencil_encoding::hex::encode(&Sha256::digest(wasm));
	if !digest.eq_ignore_ascii_case(grammar.sha256) {
		return Err(GrammarError::Integrity {
			language: grammar.language,
			reason:   format!(
				"{}: SHA-256 mismatch (expected {}, got {digest})",
				grammar.file, grammar.sha256
			),
		});
	}
	Ok(())
}

/// Decompresses a `.zst` frame and verifies its size and SHA-256 against
/// `grammar`.
#[cfg(native)]
pub fn decompress_and_verify(
	grammar: &WasmGrammar,
	compressed: &[u8],
) -> Result<Vec<u8>, GrammarError> {
	use std::io::Read;

	let mut decoder = ruzstd::decoding::StreamingDecoder::new(compressed).map_err(|err| {
		GrammarError::Decompress { language: grammar.language, reason: err.to_string() }
	})?;
	let cap = usize::try_from(grammar.size).unwrap_or(0).min(64 << 20);
	let mut wasm = Vec::with_capacity(cap);
	// Cap decompressed output slightly above expected size to guard against
	// malformed/bomb frames.
	let limit = grammar.size.saturating_add(1024);
	decoder
		.by_ref()
		.take(limit)
		.read_to_end(&mut wasm)
		.map_err(|err| GrammarError::Decompress {
			language: grammar.language,
			reason:   err.to_string(),
		})?;
	verify_wasm_bytes(grammar, &wasm)?;
	Ok(wasm)
}

/// Downloads, decompresses, verifies, and atomically installs `grammar` into
/// the configured grammar cache directory (set via [`set_grammar_dir`]).
///
/// Pass `base_url = None` to download from `stencil-hq/wasm-grammars` on GitHub
/// Releases (or honors `STENCIL_GRAMMARS_URL` when set).
#[cfg(native)]
pub fn download_grammar(
	grammar: &'static WasmGrammar,
	base_url: Option<&str>,
) -> Result<PathBuf, GrammarError> {
	let dir = grammar_dir().ok_or(GrammarError::NoGrammarDir)?;
	let dest = dir.join(grammar.file);
	if dest.is_file() {
		return Ok(dest);
	}
	{
		let mut state = DOWNLOAD_STATE.lock();
		if let Some(failed) = state.failed_at.get(grammar.file)
			&& failed.elapsed() < RETRY_AFTER_FAILURE
		{
			return Err(GrammarError::Backoff { language: grammar.language });
		}
		if !state.inflight.insert(grammar.file) {
			return Err(GrammarError::Download {
				language: grammar.language,
				reason:   "download already in progress".to_owned(),
			});
		}
	}

	let result = download_grammar_inner(grammar, &dir, &dest, base_url);

	{
		let mut state = DOWNLOAD_STATE.lock();
		state.inflight.remove(grammar.file);
		match &result {
			Ok(_) => {
				state.failed_at.remove(grammar.file);
			},
			Err(_) => {
				state
					.failed_at
					.insert(grammar.file, web_time::Instant::now());
			},
		}
	}

	result
}

/// Clears any failure backoff for `grammar` so an explicit user-triggered
/// download can retry immediately.
#[cfg(native)]
pub fn clear_download_backoff(grammar: &WasmGrammar) {
	DOWNLOAD_STATE.lock().failed_at.remove(grammar.file);
}

#[cfg(native)]
fn download_grammar_inner(
	grammar: &WasmGrammar,
	dir: &std::path::Path,
	dest: &std::path::Path,
	base_url: Option<&str>,
) -> Result<PathBuf, GrammarError> {
	use std::io::Read;

	let env_url = std::env::var("STENCIL_GRAMMARS_URL").ok();
	let effective_base = base_url.or(env_url.as_deref());
	let url = grammar.asset_url(effective_base);
	tracing::debug!(language = grammar.language, %url, "downloading tree-sitter wasm grammar");

	let config = stencil_thread::ureq::config()
		.timeout_global(Some(DOWNLOAD_TIMEOUT))
		.timeout_connect(Some(std::time::Duration::from_secs(15)))
		.http_status_as_error(false)
		.user_agent("stencil-ast/0.1")
		.build();
	let agent = stencil_thread::ureq::agent(config);
	let mut response = agent
		.get(&url)
		.call()
		.map_err(|err| GrammarError::Download {
			language: grammar.language,
			reason:   err.to_string(),
		})?;
	let status = response.status().as_u16();
	if !(200..300).contains(&status) {
		return Err(GrammarError::Download {
			language: grammar.language,
			reason:   format!("HTTP {status} from {url}"),
		});
	}
	// Compressed asset should never be larger than the uncompressed size plus
	// framing overhead (cap at 32 MiB).
	let max_compressed = grammar.size.saturating_add(1 << 20).min(32 << 20);
	let mut compressed = Vec::new();
	response
		.body_mut()
		.as_reader()
		.take(max_compressed)
		.read_to_end(&mut compressed)
		.map_err(|err| GrammarError::Download {
			language: grammar.language,
			reason:   err.to_string(),
		})?;

	let wasm = decompress_and_verify(grammar, &compressed)?;

	std::fs::create_dir_all(dir).map_err(|err| GrammarError::Io {
		language: grammar.language,
		reason:   format!("creating {}: {err}", dir.display()),
	})?;
	let part = dir.join(format!("{}.part.{}", grammar.file, std::process::id()));
	if let Err(err) = std::fs::write(&part, &wasm) {
		let _ = std::fs::remove_file(&part);
		return Err(GrammarError::Io {
			language: grammar.language,
			reason:   format!("writing {}: {err}", part.display()),
		});
	}
	if let Err(err) = std::fs::rename(&part, dest) {
		let _ = std::fs::remove_file(&part);
		return Err(GrammarError::Io {
			language: grammar.language,
			reason:   format!("renaming to {}: {err}", dest.display()),
		});
	}
	tracing::info!(
		language = grammar.language,
		file = grammar.file,
		bytes = wasm.len(),
		"installed tree-sitter wasm grammar"
	);
	Ok(dest.to_path_buf())
}

/// Spawns a background download for `lang`'s WebAssembly grammar on a utility
/// thread, invoking `on_done` when finished.
#[cfg(native)]
pub fn download_grammar_async(
	lang: crate::Lang,
	force_retry: bool,
	on_done: impl FnOnce(Result<PathBuf, GrammarError>) + Send + 'static,
) {
	let Some(grammar) = lang.wasm_grammar() else {
		on_done(Err(GrammarError::Invalid {
			language: lang.canonical_name(),
			reason:   "grammar is built in".to_owned(),
		}));
		return;
	};
	if force_retry {
		clear_download_backoff(grammar);
	}
	let spawned = stencil_thread::Builder::new("ast-grammar-dl", stencil_thread::Qos::Utility)
		.spawn(move || {
			let res = download_grammar(grammar, None);
			on_done(res);
		});
	if let Err(err) = spawned {
		tracing::warn!(language = grammar.language, %err, "failed to spawn grammar download thread");
	}
}

/// Parses `source` as `language`, using this thread's wasm-capable parser when
/// `language` is a wasm grammar.
#[cfg(native)]
pub fn parse(
	language: &Language,
	source: &str,
	old_tree: Option<&Tree>,
) -> Result<Option<Tree>, GrammarError> {
	#[cfg(desktop)]
	if language.is_wasm() {
		return parse_wasm_str(language, source, old_tree);
	}
	let mut parser = Parser::new();
	parser
		.set_language(language)
		.map_err(|err| GrammarError::Parser(err.to_string()))?;
	Ok(parser.parse(source, old_tree))
}

/// Parses a [`Rope`] directly by streaming its leaf chunks into tree-sitter
/// without allocating a contiguous copy of the file.
#[cfg(native)]
pub fn parse_rope(
	language: &Language,
	rope: &Rope,
	old_tree: Option<&Tree>,
) -> Result<Option<Tree>, GrammarError> {
	#[cfg(desktop)]
	if language.is_wasm() {
		return parse_wasm_rope(language, rope, old_tree);
	}
	let mut parser = Parser::new();
	parser
		.set_language(language)
		.map_err(|err| GrammarError::Parser(err.to_string()))?;
	Ok(parse_rope_with(&mut parser, rope, old_tree))
}

#[cfg(native)]
fn parse_rope_with(parser: &mut Parser, rope: &Rope, old_tree: Option<&Tree>) -> Option<Tree> {
	let len = rope.len();
	parser.parse_with_options(
		&mut |byte_offset: usize, _position: tree_sitter::Point| -> &[u8] {
			if byte_offset >= len {
				return &[];
			}
			let cursor = rope.cursor(byte_offset);
			let leaf = cursor.chunk();
			let in_leaf = byte_offset - cursor.offset();
			&leaf.as_bytes()[in_leaf..]
		},
		old_tree,
		None,
	)
}

#[cfg(desktop)]
fn with_wasm_parser<R>(
	language: &Language,
	bytes: usize,
	f: impl FnOnce(&mut Parser) -> R,
) -> Result<R, GrammarError> {
	WASM_PARSER.with_borrow_mut(|slot| {
		let mut wasm = match slot.take() {
			Some(wasm) if wasm.parsed < WASM_STORE_BYTE_BUDGET => wasm,
			_ => {
				let mut parser = Parser::new();
				let store =
					WasmStore::new(&ENGINE).map_err(|err| GrammarError::Parser(err.to_string()))?;
				parser
					.set_wasm_store(store)
					.map_err(|err| GrammarError::Parser(err.to_string()))?;
				WasmParser { parser, parsed: 0 }
			},
		};
		wasm
			.parser
			.set_language(language)
			.map_err(|err| GrammarError::Parser(err.to_string()))?;
		let res = f(&mut wasm.parser);
		wasm.parsed += bytes;
		*slot = Some(wasm);
		Ok(res)
	})
}

#[cfg(desktop)]
fn parse_wasm_str(
	language: &Language,
	source: &str,
	old_tree: Option<&Tree>,
) -> Result<Option<Tree>, GrammarError> {
	with_wasm_parser(language, source.len(), |parser| parser.parse(source, old_tree))
}

#[cfg(desktop)]
fn parse_wasm_rope(
	language: &Language,
	rope: &Rope,
	old_tree: Option<&Tree>,
) -> Result<Option<Tree>, GrammarError> {
	with_wasm_parser(language, rope.len(), |parser| parse_rope_with(parser, rope, old_tree))
}

#[cfg(all(test, desktop))]
mod tests {
	use super::*;

	static BROKEN: WasmGrammar = WasmGrammar::new("broken", "broken", "broken.wasm", "", 0);

	/// A damaged or foreign `.wasm` in the grammar directory is an error, not
	/// a crash. Creating the store is what crashed Windows builds whose
	/// tree-sitter called wasmtime through dllimport stubs (0.9.55–0.9.56).
	#[test]
	fn damaged_wasm_grammar_is_an_error() {
		let cases: [&[u8]; 5] = [
			b"",
			b"\0asm",
			// A header and a section whose length runs past the end.
			b"\0asm\x01\0\0\0\x01\xff\xff\xff\xff\x0f",
			b"not a wasm module",
			// A valid empty module: no dylink section, no language.
			b"\0asm\x01\0\0\0",
		];
		for bytes in cases {
			assert!(
				matches!(BROKEN.compile(bytes), Err(GrammarError::Invalid { language: "broken", .. })),
				"{bytes:?}"
			);
		}
	}

	/// A thread's wasm-capable parser parses with a store attached.
	#[test]
	fn wasm_store_parser_parses() {
		let language: Language = tree_sitter_json::LANGUAGE.into();
		let tree = with_wasm_parser(&language, 0, |parser| parser.parse("[1]", None))
			.expect("a wasm store starts")
			.expect("the source parses");
		assert!(!tree.root_node().has_error());
	}
}
