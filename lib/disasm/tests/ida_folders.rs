//! Function folders in a real IDA database, driven through a
//! [`DisasmSession`].
//!
//! `cargo test -p stencil-disasm --test ida_folders -- --ignored`, with
//! `STENCIL_DISASM_BINARY` naming another executable to analyze.

#![cfg(native)]

use std::{
	env, fs,
	path::PathBuf,
	time::{Duration, Instant},
};

use flume::Receiver;
use stencil_disasm::{
	BackendConfig, BackendId, DisasmError, DisasmEvent, DisasmOp, DisasmReply, FunctionInfo,
	FunctionLink, ListSort, OpenOptions, supervisor::DisasmSession,
};
use stencil_thread::Wake;
use tempfile::TempDir;

const OPEN_TIMEOUT: Duration = Duration::from_mins(5);
const REPLY_TIMEOUT: Duration = Duration::from_mins(1);

/// Helpers the scenarios call in the worker. `FAULTS` holds the `(method,
/// path)` tree writes that fail without doing anything.
const HELPERS: &str = r"
import __main__ as worker
import ida_dirtree

FAULTS = set()
TREE = worker._func_dirtree()

class FaultyTree:
    def __getattr__(self, name):
        method = getattr(TREE, name)
        def call(*args):
            if args and isinstance(args[0], str) and (name, args[0]) in FAULTS:
                return ida_dirtree.DTE_CANT_RENAME
            return method(*args)
        return call

worker._func_dirtree = FaultyTree

class Entries(ida_dirtree.dirtree_visitor_t):
    def __init__(self):
        super().__init__()
        self.found = []

    def visit(self, cursor, entry):
        self.found.append((TREE.get_abspath(cursor), cursor.rank, entry.isdir))
        return 0

def entries():
    visitor = Entries()
    TREE.traverse(visitor)
    return visitor.found

def link(path):
    code = TREE.link(path)
    assert code == ida_dirtree.DTE_OK, TREE.errstr(code)
";

struct Ida {
	session: DisasmSession,
	woken:   Receiver<()>,
	_files:  TempDir,
}

struct Answer {
	result: Result<DisasmReply, DisasmError>,
	dirty:  bool,
}

impl Ida {
	/// A new database of a copy of the binary, both in a temporary directory.
	fn open() -> Self {
		let binary = env::var_os("STENCIL_DISASM_BINARY").map_or_else(
			|| match env::var_os("SystemRoot") {
				Some(root) => PathBuf::from(root).join("System32").join("whoami.exe"),
				None => PathBuf::from("/bin/ls"),
			},
			PathBuf::from,
		);
		let files = tempfile::tempdir().unwrap();
		let path = files.path().join(binary.file_name().unwrap());
		fs::copy(&binary, &path).unwrap();

		let (tx, woken) = flume::bounded(1);
		let options = OpenOptions {
			path,
			slice_arch: None,
			backend: Some(BackendId::Ida),
			config: BackendConfig {
				store_root: Some(files.path().join("store")),
				..BackendConfig::default()
			},
		};
		let ida =
			Self { session: DisasmSession::start(options, Wake::Channel(tx)), woken, _files: files };
		ida.wait(OPEN_TIMEOUT, |event| match event {
			DisasmEvent::Opened { .. } => Some(()),
			DisasmEvent::OpenFailed { message } => panic!("IDA did not open the binary: {message}"),
			_ => None,
		});
		ida.exec(HELPERS);
		ida
	}

	fn wait<T>(&self, timeout: Duration, mut pick: impl FnMut(DisasmEvent) -> Option<T>) -> T {
		let deadline = Instant::now() + timeout;
		loop {
			while let Some(event) = self.session.try_recv() {
				if let DisasmEvent::WorkerExited { message } = event {
					panic!("the worker exited: {message}");
				}
				if let Some(picked) = pick(event) {
					return picked;
				}
			}
			let left = deadline.saturating_duration_since(Instant::now());
			self.woken.recv_timeout(left).expect("IDA answers in time");
		}
	}

	fn ask(&self, op: DisasmOp) -> Answer {
		let asked = self.session.submit(op);
		self.wait(REPLY_TIMEOUT, |event| match event {
			DisasmEvent::Reply { ticket, result, dirty } if ticket == asked => {
				Some(Answer { result, dirty })
			},
			_ => None,
		})
	}

	/// Run an edit that succeeds and leaves the database dirty.
	fn edit(&self, op: DisasmOp) {
		let answer = self.ask(op);
		assert!(matches!(answer.result, Ok(DisasmReply::Mutation(_))), "{:?}", answer.result);
		assert!(answer.dirty);
	}

	/// Run an edit that fails; its message and the dirty state after it.
	fn refused(&self, op: DisasmOp) -> (String, bool) {
		let answer = self.ask(op);
		(answer.result.unwrap_err().to_string(), answer.dirty)
	}

	/// Run Python in the worker; the `repr` of its last expression.
	fn exec(&self, code: &str) -> String {
		match self.ask(DisasmOp::Exec { code: code.to_owned() }).result {
			Ok(DisasmReply::Exec(ran)) => {
				assert_eq!(ran.error, None, "in {code}");
				ran.value.unwrap_or_default()
			},
			other => panic!("unexpected reply: {other:?}"),
		}
	}

	fn save(&self) {
		let answer = self.ask(DisasmOp::Save);
		assert!(matches!(answer.result, Ok(DisasmReply::Saved { .. })), "{:?}", answer.result);
		assert!(!answer.dirty);
	}

	/// Whether the worker has unsaved changes, asked with a read.
	fn is_dirty(&self) -> bool {
		self
			.ask(DisasmOp::ListFunctionFolders { named_only: false })
			.dirty
	}

	/// Every entry of the function tree with its position.
	fn entries(&self) -> String {
		self.exec("entries()")
	}

	fn functions(&self, folder: Option<&str>) -> Vec<FunctionInfo> {
		let answer = self.ask(DisasmOp::ListFunctions {
			offset:     0,
			limit:      20_000,
			filter:     None,
			sort:       ListSort::Address,
			named_only: false,
			folder:     folder.map(str::to_owned),
		});
		match answer.result {
			Ok(DisasmReply::Functions(list)) => list.items,
			other => panic!("unexpected reply: {other:?}"),
		}
	}

	/// The functions `folder` lists, each of which says it is in there.
	fn listed(&self, folder: &str) -> Vec<u64> {
		let functions = self.functions(Some(folder));
		for function in &functions {
			assert_eq!(function.folder.as_deref(), Some(folder));
		}
		functions.iter().map(|function| function.ea).collect()
	}

	/// Path and function count of the folders at or under `root`.
	fn folders(&self, root: &str) -> Vec<(String, u64)> {
		match self
			.ask(DisasmOp::ListFunctionFolders { named_only: false })
			.result
		{
			Ok(DisasmReply::FunctionFolders(folders)) => folders
				.into_iter()
				.filter(|folder| {
					folder
						.path
						.strip_prefix(root)
						.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
				})
				.map(|folder| (folder.path, folder.functions))
				.collect(),
			other => panic!("unexpected reply: {other:?}"),
		}
	}

	/// The folder a list of all functions gives for `ea`.
	fn own_folder(&self, ea: u64) -> Option<String> {
		self
			.functions(None)
			.into_iter()
			.find(|function| function.ea == ea)
			.unwrap()
			.folder
	}

	fn close(self) {
		let answer = self.ask(DisasmOp::Close { save: false });
		assert!(matches!(answer.result, Ok(DisasmReply::Closed)), "{:?}", answer.result);
	}
}

fn links(functions: &[&FunctionInfo], folder: &str) -> Vec<FunctionLink> {
	functions
		.iter()
		.map(|function| FunctionLink { ea: function.ea, folder: folder.to_owned() })
		.collect()
}

fn create(path: &str, functions: Vec<FunctionLink>) -> DisasmOp {
	DisasmOp::CreateFunctionFolder { path: path.to_owned(), functions }
}

fn relocate(functions: Vec<FunctionLink>, folder: &str) -> DisasmOp {
	DisasmOp::MoveFunctions { functions, folder: folder.to_owned() }
}

/// Each scenario has folders and functions of its own.
#[test]
#[ignore = "needs IDA"]
fn folder_edits_in_a_real_database() {
	let ida = Ida::open();
	// IDA sorts some into folders of its own. A plain name can go into Python.
	let mut functions = ida.functions(Some("/"));
	functions.retain(|function| {
		function
			.name
			.bytes()
			.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
	});
	assert!(functions.len() >= 9, "the binary has too few functions");

	a_move_takes_the_clicked_entry(&ida, &functions[0]);
	links_from_two_folders_end_as_one_entry(&ida, &functions[1]);
	deleting_a_folder_keeps_the_other_entries(&ida, &functions[2]);
	a_stale_link_is_refused(&ida, &functions[3], &functions[4]);
	an_undone_edit_leaves_no_trace(&ida, &functions[5], &functions[6]);
	a_failed_undo_shows_what_is_there(&ida, &functions[7], &functions[8]);
	ida.close();
}

fn a_move_takes_the_clicked_entry(ida: &Ida, function: &FunctionInfo) {
	let ea = function.ea;
	ida.edit(create("/click", Vec::new()));
	ida.edit(create("/click/a", links(&[function], "/")));
	ida.edit(create("/click/b", Vec::new()));
	ida.edit(create("/click/c", Vec::new()));
	ida.exec(&format!("link('/click/b/{}')", function.name));
	assert_eq!((ida.listed("/click/a"), ida.listed("/click/b")), (vec![ea], vec![ea]));
	assert_eq!(ida.own_folder(ea).as_deref(), Some("/click/a"));

	// Either entry can be the clicked one, whichever IDA finds first.
	ida.edit(relocate(links(&[function], "/click/b"), "/click/c"));
	assert_eq!(ida.listed("/click/a"), [ea]);
	assert!(ida.listed("/click/b").is_empty());
	assert_eq!(ida.listed("/click/c"), [ea]);
	ida.edit(relocate(links(&[function], "/click/a"), "/click/b"));
	assert!(ida.listed("/click/a").is_empty());
	assert_eq!((ida.listed("/click/b"), ida.listed("/click/c")), (vec![ea], vec![ea]));

	// Out of one folder, then out of the other. The second only drops an entry,
	// which is a change to save like any other.
	ida.edit(relocate(links(&[function], "/click/c"), "/"));
	ida.save();
	assert_eq!(ida.listed("/click/b"), [ea]);
	assert!(ida.listed("/click/c").is_empty());
	ida.edit(relocate(links(&[function], "/click/b"), "/"));
	assert!(ida.listed("/click/b").is_empty());
	assert_eq!(ida.own_folder(ea), None);
	let at_root = ida.exec(&format!("[e[0] for e in entries()].count('/{}')", function.name));
	assert_eq!(at_root, "1");
}

fn links_from_two_folders_end_as_one_entry(ida: &Ida, function: &FunctionInfo) {
	ida.edit(create("/both", Vec::new()));
	ida.edit(create("/both/a", links(&[function], "/")));
	ida.edit(create("/both/b", Vec::new()));
	ida.edit(create("/both/c", Vec::new()));
	ida.exec(&format!("link('/both/b/{}')", function.name));

	let mut both = links(&[function, function], "/both/a");
	both.extend(links(&[function], "/both/b"));
	ida.edit(relocate(both, "/both/c"));
	assert_eq!(ida.listed("/both/c"), [function.ea]);
	assert_eq!(ida.folders("/both"), [
		(String::from("/both"), 0),
		(String::from("/both/a"), 0),
		(String::from("/both/b"), 0),
		(String::from("/both/c"), 1),
	]);
	let listed = ida.exec(&format!("sum(e[0].endswith('/{}') for e in entries())", function.name));
	assert_eq!(listed, "1");
}

fn deleting_a_folder_keeps_the_other_entries(ida: &Ida, function: &FunctionInfo) {
	ida.edit(create("/gone", Vec::new()));
	ida.edit(create("/gone/a", links(&[function], "/")));
	ida.edit(create("/gone/b", Vec::new()));
	ida.exec(&format!("link('/gone/b/{}')", function.name));

	ida.edit(DisasmOp::DeleteFunctionFolder { path: String::from("/gone/b") });
	assert_eq!(ida.listed("/gone"), [function.ea]);
	assert_eq!(ida.listed("/gone/a"), [function.ea]);
	// The parent lists it already.
	ida.edit(DisasmOp::DeleteFunctionFolder { path: String::from("/gone/a") });
	assert_eq!(ida.folders("/gone"), [(String::from("/gone"), 1)]);

	ida.save();
	ida.edit(DisasmOp::RenameFunctionFolder {
		path:     String::from("/gone"),
		new_path: String::from("/renamed"),
	});
	assert!(ida.folders("/gone").is_empty());
	assert_eq!(ida.listed("/renamed"), [function.ea]);
}

fn a_stale_link_is_refused(ida: &Ida, moved: &FunctionInfo, other: &FunctionInfo) {
	ida.edit(create("/stale", Vec::new()));
	ida.edit(create("/stale/a", links(&[moved], "/")));
	ida.edit(create("/stale/b", Vec::new()));
	ida.save();
	let before = ida.entries();

	for (folder, target) in [
		("/stale/b", "/stale"),
		// The function is not where it is said to be, even if it is to go there.
		("/stale/b", "/stale/b"),
		("/", "/stale/a"),
		("/stale/missing", "/stale/b"),
	] {
		let mut stale = links(&[other], "/");
		stale.extend(links(&[moved], folder));
		let (message, dirty) = ida.refused(relocate(stale, target));
		assert!(message.contains("it is not in"), "{message}");
		assert!(!dirty);
	}
	let (message, dirty) = ida.refused(create("/stale/c", links(&[moved], "/stale/b")));
	assert!(message.contains("it is not in stale/b"), "{message}");
	assert!(!dirty);
	assert_eq!(ida.entries(), before);
}

fn an_undone_edit_leaves_no_trace(ida: &Ida, first: &FunctionInfo, second: &FunctionInfo) {
	ida.edit(create("/undo", Vec::new()));
	ida.edit(create("/undo/a", links(&[first, second], "/")));
	ida.edit(create("/undo/b", Vec::new()));
	ida.save();
	let before = ida.entries();
	let both = || links(&[first, second], "/undo/a");

	ida.exec(&format!("FAULTS.add(('rename', '/undo/a/{}'))", second.name));
	let fail_all = |was_dirty: bool| {
		for op in [
			relocate(both(), "/undo/b"),
			create("/undo/c/d", both()),
			DisasmOp::DeleteFunctionFolder { path: String::from("/undo/a") },
			// Nowhere to go: IDA itself refuses this one.
			DisasmOp::RenameFunctionFolder {
				path:     String::from("/undo/a"),
				new_path: String::from("/undo/missing/a"),
			},
		] {
			let shown = format!("{op:?}");
			let (message, dirty) = ida.refused(op);
			assert!(!message.contains("not fully restored"), "{shown}: {message}");
			assert_eq!(dirty, was_dirty, "{shown}");
			assert_eq!(ida.is_dirty(), was_dirty, "{shown}");
			assert_eq!(ida.listed("/undo/a").len(), 2, "{shown}");
		}
	};
	fail_all(false);
	assert_eq!(ida.entries(), before);

	// What was unsaved before stays unsaved.
	ida.edit(create("/undo/kept", Vec::new()));
	let before = ida.entries();
	fail_all(true);
	assert_eq!(ida.entries(), before);
	ida.exec("FAULTS.clear()");
}

fn a_failed_undo_shows_what_is_there(ida: &Ida, first: &FunctionInfo, second: &FunctionInfo) {
	ida.edit(create("/stuck", Vec::new()));
	ida.edit(create("/stuck/a", links(&[first, second], "/")));
	ida.edit(create("/stuck/b", Vec::new()));
	ida.save();

	// The second move fails, and so does taking the first one back.
	ida.exec(&format!(
		"FAULTS.update([('rename', '/stuck/a/{}'), ('rename', '/stuck/b/{}')])",
		second.name, first.name
	));
	let (message, dirty) = ida.refused(relocate(links(&[first, second], "/stuck/a"), "/stuck/b"));
	assert!(message.contains("not fully restored"), "{message}");
	assert!(dirty);
	assert!(ida.is_dirty());
	assert_eq!(ida.folders("/stuck"), [
		(String::from("/stuck"), 0),
		(String::from("/stuck/a"), 1),
		(String::from("/stuck/b"), 1),
	]);
	assert_eq!(ida.listed("/stuck/a"), [second.ea]);
	assert_eq!(ida.listed("/stuck/b"), [first.ea]);
	ida.exec("FAULTS.clear()");
}
