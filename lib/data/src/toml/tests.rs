use serde_json::json;

use super::{edit, parse};
use crate::{EditError, New, NodeId, Op, Seg, Tree, Value, apply, binary::MAX_DEPTH};

const CARGO: &str = r#"# The Tern binary.
[package]
name = "tern"
version.workspace = true
edition.workspace = true
description = "A terminal"

[dependencies]
serde = { version = "1", features = ["derive"] }
tokio = { workspace = true }
log = "0.4" # logging

[dev-dependencies]
insta = "1"

[target.'cfg(unix)'.dependencies]
libc = "0.2"

[target.'cfg(windows)'.dependencies]
windows = { version = "0.58", features = [
	"Win32_Foundation",
	"Win32_System",
] }

[[bin]]
name = "tern"
path = "src/main.rs"

[[bin]]
name = "tern-cli"
path = "src/cli.rs"

[features]
default = ["gui"]
gui = []
"#;

const PYPROJECT: &str = r#"[build-system]
requires = ["hatchling"]
build-backend = "hatchling.build"

[project]
name = 'spam'
version = "2.0.1"
dependencies = [
    "httpx",
    "gidgethub[httpx]>4.0.0",
    # pinned for py3.8
    "django>2.1; os_name != 'nt'",
]
authors = [{ name = "Ada", email = "ada@example.com" }]

[project.optional-dependencies]
gui = ["PyQt5"]

[tool.ruff]
line-length = 100
lint.select = ["E", "F"]
lint.ignore = ["E501"]
"#;

const CONFIG: &str = r#"# Server settings
title   = "My app"
port    = 8080
debug   = false

[database]
host     = "db.local"  # primary
port     = 5432
timeout  = 30.5
started  = 1979-05-27T07:32:00Z

# Feature flags
[flags]
beta = true
"#;

/// The node at `path` (`/`-separated keys, numbers index lists).
fn at(tree: &Tree, path: &str) -> NodeId {
	let segs: Vec<Seg> = path
		.split('/')
		.filter(|p| !p.is_empty())
		.map(|p| p.parse().map_or_else(|_| Seg::key(p), Seg::Index))
		.collect();
	tree
		.find(&segs)
		.unwrap_or_else(|| panic!("no node at {path}"))
}

/// `text` after `op`, checked to parse cleanly.
fn edited<'v>(text: &str, op: impl FnOnce(&Tree) -> Op<'v>) -> String {
	let tree = parse(text);
	assert_eq!(tree.errors, [], "{text}");
	let splices = edit(&tree, text, &op(&tree)).unwrap_or_else(|e| panic!("edit failed: {e}"));
	let out = apply(text, &splices);
	assert_eq!(parse(&out).errors, [], "{out}");
	out
}

fn set(text: &str, path: &str, value: New<'_>) -> String {
	edited(text, |t| Op::Set { node: at(t, path), value })
}

fn insert<'v>(
	text: &str,
	path: &str,
	index: usize,
	key: Option<&'v str>,
	value: New<'v>,
) -> String {
	edited(text, |t| {
		let parent = at(t, path);
		let index = index.min(t.node(parent).children.len());
		Op::Insert { parent, index, key, value }
	})
}

fn remove(text: &str, path: &str) -> String {
	edited(text, |t| Op::Remove { node: at(t, path) })
}

fn move_to(text: &str, path: &str, index: usize) -> String {
	edited(text, |t| Op::Move { node: at(t, path), index })
}

fn json(tree: &Tree) -> serde_json::Value {
	tree.to_json(NodeId::ROOT)
}

const VALUES: &str = r#"a = "tab\there \u00e9"
b = 'C:\path'
c = """
line one
line two \
    joined"""
d = '''
raw \n'''
e = 0xff
f = 0o17
g = 0b101
h = 1_000
i = -17
j = 3.25e2
k = inf
l = -inf
m = nan
n = true
o = 1979-05-27T07:32:00-08:00
p = 1979-05-27 07:32:00.5
q = 1979-05-27
r = 07:32:00
s = 99999999999999999999
t = ""
"#;

// ── Parsing ────────────────────────────────────────────────────────────

#[test]
fn values_of_every_kind() {
	let text = VALUES;
	let tree = parse(text);
	assert_eq!(tree.errors, []);
	let v = |p: &str| tree.node(at(&tree, p)).value.clone();
	assert_eq!(v("a"), Value::Str("tab\there é".into()));
	assert_eq!(v("b"), Value::Str("C:\\path".into()));
	assert_eq!(v("c"), Value::Str("line one\nline two joined".into()));
	assert_eq!(v("d"), Value::Str("raw \\n".into()));
	assert_eq!(v("e"), Value::Int(255));
	assert_eq!(v("f"), Value::Int(15));
	assert_eq!(v("g"), Value::Int(5));
	assert_eq!(v("h"), Value::Int(1000));
	assert_eq!(v("i"), Value::Int(-17));
	assert_eq!(v("j"), Value::Float(325.0));
	assert_eq!(v("k"), Value::Float(f64::INFINITY));
	assert_eq!(v("l"), Value::Float(f64::NEG_INFINITY));
	assert!(matches!(v("m"), Value::Float(f) if f.is_nan()));
	assert_eq!(v("n"), Value::Bool(true));
	assert_eq!(v("o"), Value::Date("1979-05-27T07:32:00-08:00".into()));
	assert_eq!(v("p"), Value::Date("1979-05-27 07:32:00.5".into()));
	assert_eq!(v("q"), Value::Date("1979-05-27".into()));
	assert_eq!(v("r"), Value::Date("07:32:00".into()));
	assert_eq!(v("s"), Value::Number("99999999999999999999".into()));
	assert_eq!(v("t"), Value::Str(String::new()));
	let o = tree.node(at(&tree, "o"));
	assert_eq!(&text[o.span.clone()], "1979-05-27T07:32:00-08:00");
}

#[test]
fn dotted_keys_and_headers_nest_one_table() {
	let text = "[a]\nx = 1\nb.c = 2\n\n[a.d]\ny = 3\n\n[e.f.g]\nz = 4\n";
	let tree = parse(text);
	assert_eq!(tree.errors, []);
	assert_eq!(
		json(&tree),
		json!({"a": {"x": 1, "b": {"c": 2}, "d": {"y": 3}}, "e": {"f": {"g": {"z": 4}}}})
	);
	let a = tree.node(at(&tree, "a"));
	assert_eq!(&text[a.span.clone()], "[a]\nx = 1\nb.c = 2");
	assert_eq!(a.entry, a.span);
	assert_eq!(a.children.len(), 3);
	let c = tree.node(at(&tree, "a/b/c"));
	assert_eq!(&text[c.entry.clone()], "b.c = 2");
	assert_eq!(&text[c.key.as_ref().unwrap().span.clone()], "c");
	// Implicit tables: empty key spans at their first mention.
	let e = tree.node(at(&tree, "e"));
	let f = tree.node(at(&tree, "e/f"));
	assert_eq!(e.key.as_ref().unwrap().span, 33..33);
	assert_eq!(f.key.as_ref().unwrap().span, 35..35);
	assert!(e.span.is_empty());
	let g = tree.node(at(&tree, "e/f/g"));
	assert_eq!(&text[g.span.clone()], "[e.f.g]\nz = 4");
}

#[test]
fn arrays_of_tables_build_lists_of_maps() {
	let text = "[[fruit]]\nname = \"apple\"\n\n[fruit.physical]\ncolor = \
	            \"red\"\n\n[[fruit.variety]]\nname = \"red delicious\"\n\n[[fruit]]\nname = \
	            \"banana\"\n";
	let tree = parse(text);
	assert_eq!(tree.errors, []);
	assert_eq!(
		json(&tree),
		json!({"fruit": [
			{"name": "apple", "physical": {"color": "red"}, "variety": [{"name": "red delicious"}]},
			{"name": "banana"},
		]})
	);
	let list = tree.node(at(&tree, "fruit"));
	assert_eq!(list.value, Value::List);
	assert_eq!(&text[list.key.as_ref().unwrap().span.clone()], "fruit");
	let second = tree.node(at(&tree, "fruit/1"));
	assert_eq!(&text[second.span.clone()], "[[fruit]]\nname = \"banana\"");
	assert_eq!(list.span.end, second.span.end);
}

#[test]
fn comments_attach_to_what_follows_and_to_their_line() {
	let tree = parse(CONFIG);
	assert_eq!(tree.errors, []);
	let title = tree.node(at(&tree, "title"));
	assert_eq!(title.comments.before[0].text, "Server settings");
	let host = tree.node(at(&tree, "database/host"));
	assert_eq!(host.comments.after.as_ref().unwrap().text, "primary");
	assert_eq!(&CONFIG[host.entry.clone()], "host     = \"db.local\"  # primary");
	let flags = tree.node(at(&tree, "flags"));
	assert_eq!(flags.comments.before[0].text, "Feature flags");
	// The comment above [flags] is not part of [database]'s body.
	let db = tree.node(at(&tree, "database"));
	assert!(CONFIG[db.span.clone()].ends_with("1979-05-27T07:32:00Z"));
	let deps = parse(PYPROJECT);
	let django = deps.node(at(&deps, "project/dependencies/2"));
	assert_eq!(django.comments.before[0].text, "pinned for py3.8");
	assert!(!deps.node(at(&deps, "project/dependencies")).inline);
	assert!(deps.node(at(&deps, "project/authors")).inline);
	assert!(deps.node(at(&deps, "project/authors/0")).inline);
}

#[test]
fn realistic_files_read_to_their_values() {
	let tree = parse(CARGO);
	assert_eq!(tree.errors, []);
	assert_eq!(
		json(&tree)["target"]["cfg(windows)"]["dependencies"]["windows"]["features"],
		json!(["Win32_Foundation", "Win32_System"])
	);
	assert_eq!(json(&tree)["bin"][1]["name"], json!("tern-cli"));
	assert_eq!(json(&tree)["package"]["version"], json!({"workspace": true}));
	let tree = parse(PYPROJECT);
	assert_eq!(tree.errors, []);
	assert_eq!(
		json(&tree)["tool"]["ruff"]["lint"],
		json!({"select": ["E", "F"], "ignore": ["E501"]})
	);
}

#[test]
fn errors_are_reported_and_reading_goes_on() {
	let text = "a = 1\na = 2\nb = \nc = [1, 2\n[t]\nx = 1\n[t]\ny = 2\n[u]\nv.w = 1\n[u.v]\nok = \
	            true\n[z]\nlast = \"yes\"\n";
	let tree = parse(text);
	let messages: Vec<_> = tree.errors.iter().map(|e| e.message.as_str()).collect();
	assert_eq!(tree.errors.len(), 5, "{messages:?}");
	assert_eq!(messages[0], "duplicate key `a`");
	assert_eq!(&text[tree.errors[0].span.clone()], "a");
	assert_eq!(messages[1], "expected a value");
	assert_eq!(messages[3], "`t` is already defined");
	assert_eq!(messages[4], "`v` is already defined");
	assert_eq!(tree.node(at(&tree, "a")).value, Value::Int(1));
	assert_eq!(tree.node(at(&tree, "t/x")).value, Value::Int(1));
	assert!(tree.find(&[Seg::key("t"), Seg::key("y")]).is_none());
	assert_eq!(tree.node(at(&tree, "u/v/w")).value, Value::Int(1));
	assert_eq!(tree.node(at(&tree, "z/last")).value, Value::Str("yes".into()));
}

/// The messages of `tree`'s errors.
fn messages(tree: &Tree) -> Vec<&str> {
	tree.errors.iter().map(|e| e.message.as_str()).collect()
}

/// How deep `tree`'s deepest node sits.
fn deepest(tree: &Tree) -> usize {
	tree.ids().map(|id| tree.depth(id)).max().unwrap_or(0)
}

/// `n` keys joined by dots.
fn dotted(n: usize) -> String {
	vec!["k"; n].join(".")
}

#[test]
fn nesting_up_to_the_depth_limit_parses() {
	let arrays = |n: usize| format!("a = {}1{}", "[".repeat(n), "]".repeat(n));
	let tables = |n: usize| format!("a = {}1{}", "{a = ".repeat(n), "}".repeat(n));
	// A table 3 deep, a key 2 more and three levels for each `[{k.k = …}]`.
	let mixed = |n: usize| format!("[t.t.t]\na.a = {}1{}", "[{k.k = ".repeat(n), "}]".repeat(n));
	// Each text puts a value as deep as may be; the next one, one collection
	// more, goes past.
	let cases = [
		(arrays(MAX_DEPTH - 1), arrays(MAX_DEPTH)),
		(tables(MAX_DEPTH - 1), tables(MAX_DEPTH)),
		(mixed(41), mixed(42)),
		(format!("{} = 1", dotted(MAX_DEPTH)), format!("{} = 1", dotted(MAX_DEPTH + 1))),
		(
			format!("a = {{{} = 1}}", dotted(MAX_DEPTH - 1)),
			format!("a = {{{} = 1}}", dotted(MAX_DEPTH)),
		),
		(format!("[{}]\na = 1", dotted(MAX_DEPTH - 1)), format!("[{}]\na = 1", dotted(MAX_DEPTH))),
		(
			format!("[[{}]]\na = 1", dotted(MAX_DEPTH - 2)),
			format!("[[{}]]\na = 1", dotted(MAX_DEPTH - 1)),
		),
		(
			format!("[[k]]\n[{}]\na = 1", dotted(MAX_DEPTH - 2)),
			format!("[[k]]\n[{}]\na = 1", dotted(MAX_DEPTH - 1)),
		),
	];
	for (within, past) in cases {
		let tree = parse(&format!("{within}\n[after]\nb = 1\n"));
		assert_eq!(tree.errors, [], "{within}");
		assert_eq!(deepest(&tree), MAX_DEPTH, "{within}");
		let tree = parse(&format!("{past}\n[after]\nb = 1\n"));
		assert_eq!(messages(&tree), ["collections nest too deep"], "{past}");
		assert!(deepest(&tree) <= MAX_DEPTH, "{past}");
		assert_eq!(tree.node(at(&tree, "after/b")).value, Value::Int(1), "{past}");
	}
}

#[test]
fn a_key_past_the_depth_limit_is_reported_once_whatever_its_value() {
	for value in ["1", "[]", "{}", "[1, {k = [2]}]", "{k = 1}"] {
		for (open, close, parts) in [("", "", MAX_DEPTH + 1), ("a = {", "}", MAX_DEPTH)] {
			let key = dotted(parts);
			let text = format!("{open}{key} = {value}{close}\nb = 1\n");
			let tree = parse(&text);
			assert_eq!(messages(&tree), ["collections nest too deep"], "{open}… = {value}");
			assert_eq!(tree.errors[0].span, open.len()..open.len() + key.len(), "{open}… = {value}");
			assert_eq!(tree.node(at(&tree, "b")).value, Value::Int(1), "{open}… = {value}");
		}
	}
}

#[test]
fn values_nested_thousands_deep_are_skipped() {
	const N: usize = 12_000;
	let lines = "\nb = 1\n[t]\nc = 2\n";
	for (open, close) in [("[", "]"), ("{a = ", "}"), ("[{a.b = ", "}]"), ("[\n", "\n]")] {
		let text = format!("a = {}1{}{lines}", open.repeat(N), close.repeat(N));
		let tree = parse(&text);
		assert_eq!(messages(&tree), ["collections nest too deep"], "{open:?}");
		assert!(deepest(&tree) <= MAX_DEPTH, "{open:?}");
		assert_eq!(tree.node(at(&tree, "b")).value, Value::Int(1), "{open:?}");
		assert_eq!(tree.node(at(&tree, "t/c")).value, Value::Int(2), "{open:?}");
	}
	// Never closed: the statement is dropped, as a shallow one is.
	for (open, unclosed) in [("[", "`b` is not a value"), ("{a = ", "expected a value")] {
		let tree = parse(&format!("a = {}{lines}", open.repeat(N)));
		assert_eq!(messages(&tree), ["collections nest too deep", unclosed]);
		assert_eq!(json(&tree), json!({"b": 1, "t": {"c": 2}}));
	}
	let tree = parse(&format!("a = {}", "[".repeat(N)));
	assert_eq!(messages(&tree), ["collections nest too deep", "unclosed array"]);
	assert_eq!(tree.errors[1].span, N + 3..N + 4);
	// Keys and headers nest tables too.
	for text in
		[format!("{} = 1{lines}", dotted(N)), format!("b = 1\n[{}]\nx = 1{lines}", dotted(N))]
	{
		let tree = parse(&text);
		assert_eq!(messages(&tree), ["collections nest too deep"]);
		assert_eq!(json(&tree), json!({"b": 1, "t": {"c": 2}}));
	}
}

#[test]
fn a_skipped_value_ends_where_it_closes() {
	let depth = MAX_DEPTH - 1;
	for body in [
		"[]",
		"{}",
		"[1, [2, 3], {k = [4]}, ]",
		"{k = 1, l.m = {n = []}, \"}\" = ']'}",
		"[ # ] a comment\n\t1, # ]\n\n\t2 # [\n]",
		"[\"]\", ']', \"\\\"]\", \"\"\"\n]\"\"\", '''\n]''']",
		"[1979-05-27 07:32:00, inf, 0xff]",
	] {
		let open = format!("a = {}", "[".repeat(depth));
		let text = format!("{open}{body}, \"kept\"{}\nb = 1\n", "]".repeat(depth));
		let tree = parse(&text);
		assert_eq!(messages(&tree), ["collections nest too deep"], "{body}");
		assert_eq!(tree.errors[0].span, open.len()..open.len() + 1, "{body}");
		let list = at(&tree, &format!("a{}", "/0".repeat(depth - 1)));
		assert_eq!(tree.to_json(list), json!([null, "kept"]), "{body}");
		let skipped = tree.node(tree.node(list).children[0]);
		assert_eq!(&text[skipped.span.clone()], body);
		assert_eq!(tree.node(at(&tree, "b")).value, Value::Int(1), "{body}");
	}
	for (body, message) in [
		("[1 2]", "expected , or ]"),
		("{k = 1 l = 2}", "expected , or }"),
		("{k = 1,}", "an inline table ends without a comma"),
		("{k 1}", "expected = after the key"),
		("[x]", "`x` is not a value"),
	] {
		let text = format!("a = {}{body}{}\nb = 1\n", "[".repeat(depth), "]".repeat(depth));
		let tree = parse(&text);
		assert_eq!(messages(&tree), ["collections nest too deep", message], "{body}");
		assert_eq!(json(&tree), json!({"b": 1}), "{body}");
	}
}

#[test]
fn broken_text_refuses_edits() {
	let text = "a = \n";
	let tree = parse(text);
	assert_eq!(edit(&tree, text, &Op::Remove { node: NodeId::ROOT }), Err(EditError::Broken));
}

// ── Set ────────────────────────────────────────────────────────────────

/// The value `id` holds, as an edit would write it.
fn own(tree: &Tree, id: NodeId) -> New<'_> {
	match &tree.node(id).value {
		Value::Str(s) | Value::Date(s) => New::Str(s),
		Value::Int(i) => New::Int(*i),
		Value::Float(f) => New::Float(*f),
		Value::Bool(b) => New::Bool(*b),
		_ => New::Null,
	}
}

#[test]
fn setting_every_node_to_its_own_value_changes_nothing() {
	for text in [CARGO, PYPROJECT, CONFIG, VALUES, &CONFIG.replace('\n', "\r\n")] {
		let tree = parse(text);
		for id in tree.ids() {
			let json = tree.to_json(id);
			if json.to_string().contains("null") {
				// NaN reads as JSON null, which TOML cannot write.
				continue;
			}
			let value = match own(&tree, id) {
				New::Null => New::Json(&json),
				v => v,
			};
			let splices = edit(&tree, text, &Op::Set { node: id, value }).unwrap();
			assert_eq!(apply(text, &splices), text, "{:?}", tree.path(id));
			let n = tree.node(id);
			if !n.value.is_container() || n.inline {
				let literal = &text[n.span.clone()];
				if n.parent.is_some() && !literal.starts_with('[') {
					let splices =
						edit(&tree, text, &Op::Set { node: id, value: New::Literal(literal) }).unwrap();
					assert_eq!(apply(text, &splices), text, "{:?}", tree.path(id));
				}
			}
		}
	}
}

#[test]
fn set_keeps_quotes_comments_and_alignment() {
	assert_eq!(
		set(CONFIG, "database/host", New::Str("db.internal")),
		CONFIG.replace("\"db.local\"  # primary", "\"db.internal\"  # primary")
	);
	assert_eq!(
		set(PYPROJECT, "project/name", New::Str("eggs")),
		PYPROJECT.replace("'spam'", "'eggs'")
	);
	// A literal string switches to basic quotes only when it must.
	assert_eq!(
		set(PYPROJECT, "project/name", New::Str("it's")),
		PYPROJECT.replace("'spam'", "\"it's\"")
	);
	assert_eq!(
		set(CONFIG, "port", New::Int(9090)),
		CONFIG.replace("port    = 8080", "port    = 9090")
	);
	assert_eq!(set(CONFIG, "debug", New::Bool(true)), CONFIG.replace("false", "true"));
	assert_eq!(set(CONFIG, "database/timeout", New::Float(1.0)), CONFIG.replace("30.5", "1.0"));
	assert_eq!(set(CONFIG, "port", New::Literal("0x1F90")), CONFIG.replace("8080", "0x1F90"));
	assert_eq!(
		set(CONFIG, "title", New::Str("say \"hi\"\n")),
		CONFIG.replace("\"My app\"", r#""say \"hi\"\n""#)
	);
	// A date set to a date stays a date.
	assert_eq!(
		set(CONFIG, "database/started", New::Str("2024-01-02")),
		CONFIG.replace("1979-05-27T07:32:00Z", "2024-01-02")
	);
	assert_eq!(
		set(CONFIG, "database/started", New::Str("soon")),
		CONFIG.replace("1979-05-27T07:32:00Z", "\"soon\"")
	);
	let crlf = CONFIG.replace('\n', "\r\n");
	assert_eq!(set(&crlf, "port", New::Int(1)), crlf.replace("8080", "1"));
}

#[test]
fn set_multi_line_strings_keeps_their_delimiters() {
	let text = "doc = \"\"\"\nfirst\nsecond\"\"\"\nraw = '''\nC:\\x'''\n";
	assert_eq!(
		set(text, "doc", New::Str("one\ntwo \"\"\" three")),
		"doc = \"\"\"\none\ntwo \"\"\\\" three\"\"\"\nraw = '''\nC:\\x'''\n"
	);
	assert_eq!(
		set(text, "raw", New::Str("D:\\y")),
		"doc = \"\"\"\nfirst\nsecond\"\"\"\nraw = '''\nD:\\y'''\n"
	);
}

#[test]
fn set_containers_and_tables() {
	assert_eq!(
		set(CARGO, "dependencies/serde", New::Json(&json!({"version": "2"}))),
		CARGO.replace("{ version = \"1\", features = [\"derive\"] }", "{ version = \"2\" }")
	);
	assert_eq!(
		set(CARGO, "features/default", New::Json(&json!(["gui", "tray"]))),
		CARGO.replace("default = [\"gui\"]", "default = [\"gui\", \"tray\"]")
	);
	// A table set to a scalar becomes a key/value line.
	assert_eq!(set("x = 1\n\n[a]\nb = 2\n", "a", New::Int(3)), "x = 1\na = 3\n");
	// A table set to an object keeps its header and gets new members.
	assert_eq!(
		set("[a]\nb = 2\n\n[c]\n", "a", New::Json(&json!({"d": "e", "f": {"g": 1}}))),
		"[a]\nd = \"e\"\n\n[a.f]\ng = 1\n\n[c]\n"
	);
	assert_eq!(set("[a]\nb = 2\nc = 3\n", "a", New::Map), "[a]\n");
	// A table only sub-tables named, set to a scalar, is written anew.
	assert_eq!(set("[t.a.deps]\nx = 1\n", "t/a", New::Str("s")), "[t]\na = \"s\"\n");
	assert_eq!(
		set(CARGO, "package/version", New::Str("0.2.0")),
		CARGO.replace("version.workspace = true", "version = \"0.2.0\"")
	);
	let text = "a = 1\n";
	let tree = parse(text);
	assert_eq!(
		edit(&tree, text, &Op::Set { node: at(&tree, "a"), value: New::Null }),
		Err(EditError::Unsupported("TOML has no null"))
	);
	assert!(matches!(
		edit(&tree, text, &Op::Set { node: at(&tree, "a"), value: New::Literal("1 2") }),
		Err(EditError::Invalid(_))
	));
}

// ── Rename ─────────────────────────────────────────────────────────────

#[test]
fn rename_keys_and_every_mention_of_tables() {
	let rename = |text: &str, path: &str, key: &'static str| {
		edited(text, |t| Op::Rename { node: at(t, path), key })
	};
	assert_eq!(
		rename(CONFIG, "database/host", "hostname"),
		CONFIG.replace("host     =", "hostname     =")
	);
	assert_eq!(rename(PYPROJECT, "tool/ruff/lint", "linter"), PYPROJECT.replace("lint.", "linter."));
	assert_eq!(
		rename(PYPROJECT, "tool/ruff/lint/select", "extend-select"),
		PYPROJECT.replace("lint.select", "lint.extend-select")
	);
	assert_eq!(rename(PYPROJECT, "project", "proj"), PYPROJECT.replace("[project", "[proj"));
	assert_eq!(
		rename(CARGO, "target/cfg(unix)", "cfg(linux)"),
		CARGO.replace("'cfg(unix)'", "'cfg(linux)'")
	);
	assert_eq!(rename(CARGO, "bin", "example"), CARGO.replace("[[bin]]", "[[example]]"));
	assert_eq!(
		rename(CONFIG, "port", "the port"),
		CONFIG.replace("port    = 8080", "\"the port\"    = 8080")
	);
	let tree = parse(CONFIG);
	assert!(matches!(
		edit(&tree, CONFIG, &Op::Rename { node: at(&tree, "port"), key: "title" }),
		Err(EditError::Invalid(_))
	));
}

// ── Insert ─────────────────────────────────────────────────────────────

#[test]
fn insert_lines_copy_alignment_and_indentation() {
	assert_eq!(
		insert(CONFIG, "database", 4, Some("pool"), New::Int(8)),
		CONFIG.replace("07:32:00Z\n", "07:32:00Z\npool     = 8\n")
	);
	assert_eq!(
		insert(CONFIG, "database", 1, Some("user"), New::Str("admin")),
		CONFIG.replace("port     = 5432", "user     = \"admin\"\nport     = 5432")
	);
	// Root members go before the first table.
	assert_eq!(
		insert(CONFIG, "", 3, Some("workers"), New::Int(4)),
		CONFIG.replace("debug   = false\n", "debug   = false\nworkers = 4\n")
	);
	assert_eq!(
		insert(CONFIG, "flags", 1, Some("dark"), New::Bool(false)),
		format!("{CONFIG}dark = false\n")
	);
	assert_eq!(insert("[a]\n\n[b]\n", "a", 0, Some("x"), New::Int(1)), "[a]\nx = 1\n\n[b]\n");
	assert_eq!(
		insert("# only a comment\n\n[b]\n", "", 0, Some("x"), New::Int(1)),
		"# only a comment\n\nx = 1\n\n[b]\n"
	);
	assert_eq!(insert("", "", 0, Some("x"), New::Str("y")), "x = \"y\"\n");
	assert_eq!(
		insert(PYPROJECT, "project", 1, Some("description"), New::Str("Eggs")),
		PYPROJECT.replace("name = 'spam'\n", "name = 'spam'\ndescription = 'Eggs'\n")
	);
	let crlf = CONFIG.replace('\n', "\r\n");
	assert_eq!(
		insert(&crlf, "flags", 1, Some("dark"), New::Bool(false)),
		format!("{crlf}dark = false\r\n")
	);
	let tree = parse(CONFIG);
	assert!(matches!(
		edit(&tree, CONFIG, &Op::Insert {
			parent: at(&tree, "flags"),
			index:  0,
			key:    Some("beta"),
			value:  New::Int(1),
		}),
		Err(EditError::Invalid(_))
	));
}

#[test]
fn insert_into_dotted_and_implicit_tables() {
	assert_eq!(
		insert(PYPROJECT, "tool/ruff/lint", 2, Some("fixable"), New::Json(&json!(["ALL"]))),
		PYPROJECT.replace(
			"lint.ignore = [\"E501\"]\n",
			"lint.ignore = [\"E501\"]\nlint.fixable = [\"ALL\"]\n"
		)
	);
	assert_eq!(
		insert(PYPROJECT, "tool/ruff/lint", 0, Some("extend"), New::Bool(true)),
		PYPROJECT.replace("lint.select", "lint.extend = true\nlint.select")
	);
	assert_eq!(
		insert(CARGO, "target", 0, Some("x"), New::Int(1)),
		CARGO.replace(
			"[target.'cfg(unix)'.dependencies]",
			"[target]\nx = 1\n\n[target.'cfg(unix)'.dependencies]"
		)
	);
	assert_eq!(
		insert(CARGO, "package/version", 1, Some("path"), New::Str("..")),
		CARGO.replace(
			"version.workspace = true\n",
			"version.workspace = true\nversion.path = \"..\"\n"
		)
	);
}

#[test]
fn insert_tables_after_the_parents_last_sub_table() {
	assert_eq!(
		insert(
			PYPROJECT,
			"project",
			99,
			Some("urls"),
			New::Json(&json!({"home": "https://example.com"}))
		),
		PYPROJECT.replace(
			"gui = [\"PyQt5\"]\n",
			"gui = [\"PyQt5\"]\n\n[project.urls]\nhome = \"https://example.com\"\n"
		)
	);
	assert_eq!(insert(CONFIG, "", 99, Some("cache"), New::Map), format!("{CONFIG}\n[cache]\n"));
	assert_eq!(insert("[a]\nx = 1\n[b]\n", "a", 1, Some("c"), New::Map), "[a]\nx = 1\n[a.c]\n[b]\n");
	// Before a sibling table at the index.
	assert_eq!(
		insert(CONFIG, "", 4, Some("cache"), New::Map),
		CONFIG.replace("# Feature flags", "[cache]\n\n# Feature flags")
	);
	// Inline when the neighbours are inline tables.
	assert_eq!(
		insert(
			CARGO,
			"dependencies",
			3,
			Some("regex"),
			New::Json(&json!({"version": "1", "default-features": false}))
		),
		CARGO.replace(
			"log = \"0.4\" # logging\n",
			"log = \"0.4\" # logging\nregex = { version = \"1\", default-features = false }\n"
		)
	);
	assert_eq!(
		insert(CARGO, "target/cfg(unix)", 1, Some("dev-dependencies"), New::Map),
		CARGO
			.replace("libc = \"0.2\"\n", "libc = \"0.2\"\n\n[target.'cfg(unix)'.dev-dependencies]\n")
	);
	// A list of tables becomes [[x]] blocks.
	assert_eq!(
		insert(
			"[package]\nname = \"x\"\n",
			"",
			1,
			Some("bench"),
			New::Json(&json!([{"name": "a"}, {"name": "b"}]))
		),
		"[package]\nname = \"x\"\n\n[[bench]]\nname = \"a\"\n\n[[bench]]\nname = \"b\"\n"
	);
}

#[test]
fn insert_into_arrays_of_tables() {
	assert_eq!(
		insert(CARGO, "bin", 2, None, New::Json(&json!({"name": "tern-bench", "test": false}))),
		CARGO.replace(
			"path = \"src/cli.rs\"\n",
			"path = \"src/cli.rs\"\n\n[[bin]]\nname = \"tern-bench\"\ntest = false\n"
		)
	);
	assert_eq!(
		insert(CARGO, "bin", 1, None, New::Map),
		CARGO.replace("[[bin]]\nname = \"tern-cli\"", "[[bin]]\n\n[[bin]]\nname = \"tern-cli\"")
	);
	let tree = parse(CARGO);
	assert_eq!(
		edit(&tree, CARGO, &Op::Insert {
			parent: at(&tree, "bin"),
			index:  0,
			key:    None,
			value:  New::Int(1),
		}),
		Err(EditError::Invalid("an array of tables holds only tables".into()))
	);
}

#[test]
fn insert_into_inline_tables_and_arrays() {
	assert_eq!(
		insert(CARGO, "dependencies/tokio", 1, Some("features"), New::Json(&json!(["full"]))),
		CARGO.replace("{ workspace = true }", "{ workspace = true, features = [\"full\"] }")
	);
	assert_eq!(
		insert(CARGO, "dependencies/serde", 0, Some("optional"), New::Bool(true)),
		CARGO.replace("{ version = \"1\"", "{ optional = true, version = \"1\"")
	);
	assert_eq!(insert("a = {}\n", "a", 0, Some("b"), New::Int(1)), "a = { b = 1 }\n");
	assert_eq!(
		insert("a = { b.c = 1 }\n", "a/b", 1, Some("d"), New::Map),
		"a = { b.c = 1, b.d = {} }\n"
	);
	assert_eq!(
		insert(CARGO, "features/default", 1, None, New::Str("tray")),
		CARGO.replace("[\"gui\"]", "[\"gui\", \"tray\"]")
	);
	assert_eq!(insert("a = [1,2]\n", "a", 0, None, New::Int(0)), "a = [0,1,2]\n");
	assert_eq!(
		insert(CARGO, "features/gui", 0, None, New::Str("x")),
		CARGO.replace("gui = []", "gui = [\"x\"]")
	);
	assert_eq!(insert("a = [{ b = 1 }]\n", "a", 1, None, New::Map), "a = [{ b = 1 }, {}]\n");
	assert_eq!(
		insert("a = [{ b = 1 }]\n", "a/0", 1, Some("c"), New::Map),
		"a = [{ b = 1, c = {} }]\n"
	);
}

#[test]
fn insert_into_multi_line_arrays() {
	assert_eq!(
		insert(PYPROJECT, "project/dependencies", 3, None, New::Str("rich")),
		PYPROJECT.replace("os_name != 'nt'\",\n", "os_name != 'nt'\",\n    \"rich\",\n")
	);
	assert_eq!(
		insert(PYPROJECT, "project/dependencies", 2, None, New::Str("rich")),
		PYPROJECT.replace("    # pinned", "    \"rich\",\n    # pinned")
	);
	assert_eq!(
		insert("a = [\n  1,\n  2 # two\n]\n", "a", 2, None, New::Int(3)),
		"a = [\n  1,\n  2, # two\n  3\n]\n"
	);
	assert_eq!(insert("a = [\n]\n", "a", 0, None, New::Int(3)), "a = [\n    3,\n]\n");
	assert_eq!(
		insert(
			CARGO,
			"target/cfg(windows)/dependencies/windows/features",
			2,
			None,
			New::Str("Win32_UI")
		),
		CARGO.replace("\t\"Win32_System\",\n", "\t\"Win32_System\",\n\t\"Win32_UI\",\n")
	);
}

// ── Remove ─────────────────────────────────────────────────────────────

#[test]
fn remove_lines_with_their_comments() {
	assert_eq!(
		remove(CONFIG, "title"),
		CONFIG.replace("# Server settings\ntitle   = \"My app\"\n", "")
	);
	assert_eq!(
		remove(CONFIG, "database/host"),
		CONFIG.replace("host     = \"db.local\"  # primary\n", "")
	);
	assert_eq!(remove(CARGO, "package/version"), CARGO.replace("version.workspace = true\n", ""));
	assert_eq!(
		remove(PYPROJECT, "tool/ruff/lint"),
		PYPROJECT.replace("lint.select = [\"E\", \"F\"]\nlint.ignore = [\"E501\"]\n", "")
	);
	assert_eq!(remove("a = 1\n\nb = 2\n\nc = 3\n", "b"), "a = 1\n\nc = 3\n");
}

#[test]
fn remove_tables_with_their_bodies() {
	assert_eq!(
		remove(CONFIG, "flags"),
		CONFIG.replace("\n\n# Feature flags\n[flags]\nbeta = true\n", "\n")
	);
	assert_eq!(
		remove(CONFIG, "database"),
		CONFIG.replace(
			"[database]\nhost     = \"db.local\"  # primary\nport     = 5432\ntimeout  = \
			 30.5\nstarted  = 1979-05-27T07:32:00Z\n\n",
			""
		)
	);
	assert_eq!(
		remove(CARGO, "target"),
		CARGO
			.replace("[target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n\n", "")
			.replace(
				"[target.'cfg(windows)'.dependencies]\nwindows = { version = \"0.58\", features = \
				 [\n\t\"Win32_Foundation\",\n\t\"Win32_System\",\n] }\n\n",
				""
			)
	);
	assert_eq!(
		remove(CARGO, "bin/0"),
		CARGO.replace("[[bin]]\nname = \"tern\"\npath = \"src/main.rs\"\n\n", "")
	);
	assert_eq!(
		remove(PYPROJECT, "project"),
		PYPROJECT.split("[project]").next().unwrap().to_owned()
			+ "[tool.ruff]"
			+ PYPROJECT.split("[tool.ruff]").nth(1).unwrap()
	);
	assert_eq!(remove("[a]\nx = 1\n[a.b]\ny = 2\n[c]\n", "a"), "[c]\n");
}

#[test]
fn remove_items_and_inline_members() {
	assert_eq!(
		remove(CARGO, "dependencies/serde/version"),
		CARGO.replace("{ version = \"1\", features", "{ features")
	);
	assert_eq!(
		remove(CARGO, "dependencies/serde/features"),
		CARGO.replace(", features = [\"derive\"] }", " }")
	);
	assert_eq!(
		remove(CARGO, "dependencies/tokio/workspace"),
		CARGO.replace("{ workspace = true }", "{}")
	);
	assert_eq!(remove("a = [1, 2, 3]\n", "a/1"), "a = [1, 3]\n");
	assert_eq!(remove("a = [1, 2, 3, ]\n", "a/2"), "a = [1, 2, ]\n");
	assert_eq!(remove("a = [1]\n", "a/0"), "a = []\n");
	assert_eq!(
		remove(PYPROJECT, "project/dependencies/2"),
		PYPROJECT.replace("    # pinned for py3.8\n    \"django>2.1; os_name != 'nt'\",\n", "")
	);
	assert_eq!(remove("a = [\n  1,\n  2\n]\n", "a/1"), "a = [\n  1,\n]\n");
	assert_eq!(remove("a = { b.c = 1, b.d = 2, e = 3 }\n", "a/b"), "a = { e = 3 }\n");
}

// ── Move ───────────────────────────────────────────────────────────────

#[test]
fn move_lines_items_and_blocks() {
	assert_eq!(
		move_to(CONFIG, "database/started", 0),
		CONFIG.replace(
			"host     = \"db.local\"  # primary\nport     = 5432\ntimeout  = 30.5\nstarted  = \
			 1979-05-27T07:32:00Z",
			"started  = 1979-05-27T07:32:00Z\nhost     = \"db.local\"  # primary\nport     = \
			 5432\ntimeout  = 30.5"
		)
	);
	// Comments travel with their line.
	assert_eq!(
		move_to(CONFIG, "title", 3),
		CONFIG.replace(
			"# Server settings\ntitle   = \"My app\"\nport    = 8080\ndebug   = false",
			"port    = 8080\ndebug   = false\n# Server settings\ntitle   = \"My app\""
		)
	);
	assert_eq!(move_to(CONFIG, "port", 1), CONFIG);
	assert_eq!(move_to(CONFIG, "port", 2), CONFIG);
	assert_eq!(move_to("a = [1, 2, 3]\n", "a/0", 3), "a = [2, 3, 1]\n");
	assert_eq!(move_to("a = { x = 1, y = 2 }\n", "a/y", 0), "a = { y = 2, x = 1 }\n");
	assert_eq!(
		move_to(PYPROJECT, "project/dependencies/2", 0),
		PYPROJECT.replace(
			"    \"httpx\",\n    \"gidgethub[httpx]>4.0.0\",\n    # pinned for py3.8\n    \
			 \"django>2.1; os_name != 'nt'\",",
			"    # pinned for py3.8\n    \"django>2.1; os_name != 'nt'\",\n    \"httpx\",\n    \
			 \"gidgethub[httpx]>4.0.0\","
		)
	);
	assert_eq!(move_to("a = [\n  1,\n  2\n]\n", "a/1", 0), "a = [\n  2,\n  1,\n]\n");
	assert_eq!(
		move_to(CARGO, "bin/1", 0),
		CARGO.replace(
			"[[bin]]\nname = \"tern\"\npath = \"src/main.rs\"\n\n[[bin]]\nname = \"tern-cli\"\npath \
			 = \"src/cli.rs\"",
			"[[bin]]\nname = \"tern-cli\"\npath = \"src/cli.rs\"\n\n[[bin]]\nname = \"tern\"\npath = \
			 \"src/main.rs\""
		)
	);
	// Tables reorder among tables, lines among lines.
	assert_eq!(
		move_to(CONFIG, "flags", 0),
		CONFIG.replace(
			"[database]\nhost     = \"db.local\"  # primary\nport     = 5432\ntimeout  = \
			 30.5\nstarted  = 1979-05-27T07:32:00Z\n\n# Feature flags\n[flags]\nbeta = true",
			"# Feature flags\n[flags]\nbeta = true\n\n[database]\nhost     = \"db.local\"  # \
			 primary\nport     = 5432\ntimeout  = 30.5\nstarted  = 1979-05-27T07:32:00Z"
		)
	);
}

// ── Comment ────────────────────────────────────────────────────────────

#[test]
fn comments_are_written_replaced_and_removed() {
	let comment = |text: &str, path: &str, c: Option<&'static str>| {
		edited(text, |t| Op::Comment { node: at(t, path), text: c })
	};
	assert_eq!(
		comment(CONFIG, "port", Some("listen here")),
		CONFIG.replace("port    = 8080", "# listen here\nport    = 8080")
	);
	assert_eq!(
		comment(CONFIG, "title", Some("App\n\nsettings")),
		CONFIG.replace("# Server settings", "# App\n#\n# settings")
	);
	assert_eq!(comment(CONFIG, "title", None), CONFIG.replace("# Server settings\n", ""));
	assert_eq!(
		comment(CONFIG, "flags", Some("Toggles")),
		CONFIG.replace("# Feature flags", "# Toggles")
	);
	assert_eq!(
		comment(CONFIG, "database", Some("Storage")),
		CONFIG.replace("[database]", "# Storage\n[database]")
	);
	assert_eq!(
		comment(CARGO, "target/cfg(windows)/dependencies/windows/features/1", Some("needed")),
		CARGO.replace("\t\"Win32_System\"", "\t# needed\n\t\"Win32_System\"")
	);
	let crlf = CONFIG.replace('\n', "\r\n");
	assert_eq!(
		comment(&crlf, "port", Some("p")),
		crlf.replace("port    = 8080", "# p\r\nport    = 8080")
	);
	let tree = parse(CARGO);
	assert!(matches!(
		edit(&tree, CARGO, &Op::Comment {
			node: at(&tree, "dependencies/serde/version"),
			text: Some("x"),
		}),
		Err(EditError::Unsupported(_))
	));
}

#[test]
fn edits_at_the_edges_of_files() {
	// No line break at the end.
	assert_eq!(insert("[a]\nx = 1", "a", 1, Some("y"), New::Int(2)), "[a]\nx = 1\ny = 2");
	assert_eq!(insert("[a]\nx = 1", "", 1, Some("b"), New::Map), "[a]\nx = 1\n\n[b]");
	assert_eq!(remove("a = 1\n\n[b]\nc = 2", "b"), "a = 1\n");
	assert_eq!(remove("a = 1\n\n[b]\n", "a"), "[b]\n");
	// Keys that need quotes.
	assert_eq!(insert("[a]\n", "a", 0, Some("cfg(unix)"), New::Int(1)), "[a]\n\"cfg(unix)\" = 1\n");
	assert_eq!(
		insert(PYPROJECT, "tool", 1, Some("black"), New::Map),
		format!("{PYPROJECT}\n[tool.black]\n")
	);
	let crlf = "a = [\r\n  1,\r\n]\r\n";
	assert_eq!(insert(crlf, "a", 1, None, New::Int(2)), "a = [\r\n  1,\r\n  2,\r\n]\r\n");
	assert_eq!(remove(crlf, "a/0"), "a = [\r\n]\r\n");
	// An item's sub-tables go with it.
	assert_eq!(remove("[[x]]\na = 1\n[x.sub]\nb = 2\n[[x]]\na = 3\n", "x/0"), "[[x]]\na = 3\n");
}

#[test]
fn move_tables_among_tables() {
	assert_eq!(
		move_to(PYPROJECT, "tool", 0),
		format!(
			"[tool.ruff]{}\n\n{}",
			PYPROJECT.split("[tool.ruff]").nth(1).unwrap().trim_end(),
			PYPROJECT.split("[tool.ruff]").next().unwrap().trim_end()
		) + "\n"
	);
	let crlf = CONFIG.replace('\n', "\r\n");
	assert_eq!(
		move_to(&crlf, "database/port", 0),
		crlf.replace(
			"host     = \"db.local\"  # primary\r\nport     = 5432",
			"port     = 5432\r\nhost     = \"db.local\"  # primary"
		)
	);
	// A table's sub-tables travel with it, wherever they are.
	assert_eq!(
		move_to("[a]\nx = 1\n[b]\ny = 2\n[a.c]\nz = 3\n", "b", 0),
		"[b]\ny = 2\n[a]\nx = 1\n[a.c]\nz = 3\n"
	);
	assert_eq!(
		move_to("[a]\nx = 1\n[b]\ny = 2\n[a.c]\nz = 3\n", "a", 2),
		"[b]\ny = 2\n[a]\nx = 1\n[a.c]\nz = 3\n"
	);
}
