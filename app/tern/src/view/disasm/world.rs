//! `disasm …` world commands: a disassembler block over a synthetic database,
//! for scenarios and tests on machines without a disassembler.

#[cfg(native)]
use stencil_disasm::{
	BackendCapabilities, BinaryCounts, BinaryMeta, DisasmError, DisasmEvent, DisasmOp, DisasmReply,
	EaInfo, FunctionFolder, FunctionInfo, FunctionLink, InvalidationScope, LinearMetrics,
	MutationResult, PagedList,
	supervisor::{DisasmPeer, DisasmSession},
};
#[cfg(native)]
use stencil_harness::Settle;
#[cfg(native)]
use stencil_hash::HashMap;
#[cfg(native)]
use stencil_thread::{Builder, Qos, Wake};
use stencil_window::grammar::Grammar;

#[cfg(native)]
use super::{BackendPhase, DisasmView};
#[cfg(native)]
use crate::{
	session::{disasm::DisasmBlock, file::Where, hosts},
	view::{Tern, services::Capability},
};

/// Functions in the synthetic database: more than IDA's worker once listed.
#[cfg(native)]
pub const FUNCTIONS: u64 = 6000;
/// Address of the first one.
#[cfg(native)]
pub const FIRST_EA: u64 = 0x1_4000_1000;
/// Bytes from one's start to the next's.
#[cfg(native)]
pub const STRIDE: u64 = 0x40;
/// Most rows one page brings, as from the real workers.
#[cfg(native)]
const MAX_PAGE: usize = 20_000;

/// A `disasm` world command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum Script {
	/// Opens a disassembler block over a synthetic database of 6,000
	/// functions, none of them in a folder.
	///
	/// Settles once its lists are loaded.
	#[op("disasm fixture flat")]
	Flat,
	/// Opens a disassembler block over the same synthetic database, some of
	/// its functions in folders.
	///
	/// Settles once its lists are loaded.
	#[op("disasm fixture folders")]
	Folders,
	/// Waits until the disassembler blocks have every answer they asked for.
	#[op("disasm wait")]
	Wait,
}

impl Script {
	/// Runs it.
	#[cfg(native)]
	pub fn run(self, app: &mut Tern) -> Settle<Tern> {
		if self != Self::Wait {
			let (_, peer) = open(app);
			let mut database = Database::new(FUNCTIONS, self == Self::Folders);
			let serve = move || {
				peer.send(database.opened());
				while let Some((ticket, op)) = peer.recv() {
					peer.send(database.reply(ticket, &op));
				}
			};
			if let Err(err) = Builder::new("disasm-fixture", Qos::User).spawn(serve) {
				tracing::error!(error = %err, "failed to spawn disasm-fixture thread");
			}
		}
		Settle::Until { done: settled, then: 400.0 }
	}
}

#[cfg(native)]
fn settled(app: &Tern) -> bool {
	app.disasm.pending.values().all(|asked| asked.is_empty())
		&& app
			.stage
			.registered_views::<DisasmView>()
			.all(|view| view.phase == BackendPhase::Ready)
}

/// Opens a block whose backend is the caller.
#[cfg(native)]
pub fn open(app: &mut Tern) -> (u64, DisasmPeer) {
	let wake: Wake = app.service_wake(Capability::Disasm);
	let block = DisasmBlock::new("router.exe".into(), None, &app.session.settings.disasm);
	let id = app.session.open_disasm(hosts::LOCAL, block, Where::Tab);
	let (session, peer) = DisasmSession::pair(wake);
	app.disasm.sessions.insert(id, session);
	app.render();
	(id, peer)
}

/// The view of disassembler block `id`.
#[cfg(native)]
pub fn view(app: &Tern, id: u64) -> Option<&DisasmView> {
	app.stage.registered(id)
}

/// The view of disassembler block `id`, to change.
#[cfg(native)]
pub fn view_mut(app: &mut Tern, id: u64) -> Option<&mut DisasmView> {
	app.stage.registered_mut(id)
}

/// A made-up database, answering what the navigator asks for.
#[cfg(native)]
pub struct Database {
	/// In address order; [`Self::links`] has their folders.
	pub functions: Vec<FunctionInfo>,
	/// Folders listing a function, by its address: none, one or several.
	pub links:     HashMap<u64, Vec<String>>,
	folders:       &'static [&'static str],
}

#[cfg(native)]
impl Database {
	/// A database of `count` functions, some of them in `folders`.
	pub fn new(count: u64, folders: bool) -> Self {
		const VERBS: [&str; 8] =
			["parse", "send", "open", "close", "lookup", "update", "init", "release"];
		const NOUNS: [&str; 7] = ["packet", "route", "socket", "lease", "table", "timer", "session"];
		let mut links = HashMap::default();
		let functions = (0..count)
			.map(|i| {
				let ea = FIRST_EA + i * STRIDE;
				let size = 0x10 + i * 7 % 0x30;
				let name = if i % 3 == 2 {
					format!("sub_{ea:x}")
				} else {
					format!("{}_{}_{i}", VERBS[(i % 8) as usize], NOUNS[(i % 7) as usize])
				};
				let folder = match i {
					0..700 => Some("/net"),
					700..740 => Some("/net/dhcp"),
					740..760 => Some("/ui"),
					_ => None,
				};
				if let Some(folder) = folder.filter(|_| folders) {
					links.insert(ea, vec![folder.to_owned()]);
				}
				FunctionInfo {
					ea,
					end_ea: ea + size,
					name,
					demangled: None,
					size,
					seg: ".text".into(),
					flags: vec!["user".into()],
					xrefs: (i % 5) as u32,
					folder: None,
				}
			})
			.collect();
		let folders: &[&str] = if folders {
			&["/net", "/net/dhcp", "/ui"]
		} else {
			&[]
		};
		Self { functions, links, folders }
	}

	/// The folders listing the function at `ea`.
	pub fn folders_of(&self, ea: u64) -> &[String] {
		self.links.get(&ea).map_or(&[], Vec::as_slice)
	}

	/// The event telling that it opened.
	pub fn opened(&self) -> DisasmEvent {
		DisasmEvent::Opened {
			meta:  BinaryMeta {
				backend_label: "Fixture".into(),
				module: "router.exe".into(),
				format: "PE32+".into(),
				arch: "x86_64".into(),
				bitness: 64,
				base_ea: FIRST_EA - 0x1000,
				min_ea: FIRST_EA - 0x1000,
				max_ea: FIRST_EA + self.functions.len() as u64 * STRIDE,
				entry_ea: FIRST_EA + 1000 * STRIDE,
				capabilities: BackendCapabilities {
					decompiler: true,
					function_folders: true,
					..BackendCapabilities::default()
				},
				counts: BinaryCounts {
					functions: self.functions.len() as u64,
					..BinaryCounts::default()
				},
				..BinaryMeta::default()
			},
			dirty: false,
		}
	}

	/// The event answering `op`, asked for under `ticket`.
	pub fn reply(&mut self, ticket: u64, op: &DisasmOp) -> DisasmEvent {
		DisasmEvent::Reply { ticket, result: self.answer(op), dirty: false }
	}

	fn answer(&mut self, op: &DisasmOp) -> Result<DisasmReply, DisasmError> {
		Ok(match op {
			DisasmOp::ListFunctions { offset, limit, filter, named_only, folder, .. } => {
				let matching: Vec<&FunctionInfo> = self
					.functions
					.iter()
					.filter(|f| !named_only || f.is_named())
					.filter(|f| {
						filter
							.as_ref()
							.is_none_or(|text| f.name.contains(text.as_str()))
					})
					.filter(|f| {
						let held = self.folders_of(f.ea);
						match folder.as_deref() {
							None => true,
							Some("/") => held.is_empty(),
							Some(path) => held.iter().any(|holder| holder == path),
						}
					})
					.collect();
				let holder = |ea: u64| match folder.as_deref() {
					None | Some("/") => self.folders_of(ea).first().cloned(),
					Some(path) => Some(path.to_owned()),
				};
				DisasmReply::Functions(PagedList {
					total:  matching.len() as u64,
					offset: *offset,
					items:  matching
						.into_iter()
						.skip(*offset as usize)
						.take((*limit as usize).min(MAX_PAGE))
						.map(|f| FunctionInfo { folder: holder(f.ea), ..f.clone() })
						.collect(),
				})
			},
			DisasmOp::ListFunctionFolders { named_only } => DisasmReply::FunctionFolders(
				self
					.folders
					.iter()
					.map(|path| FunctionFolder {
						path:      (*path).to_owned(),
						functions: self
							.functions
							.iter()
							.filter(|f| self.folders_of(f.ea).iter().any(|holder| holder == path))
							.filter(|f| !named_only || f.is_named())
							.count() as u64,
					})
					.collect(),
			),
			DisasmOp::MoveFunctions { functions, folder } => {
				for FunctionLink { ea, folder: from } in functions {
					let held = self.links.entry(*ea).or_default();
					if from != "/" && !held.contains(from) {
						return Err(DisasmError::Worker(format!("{from} does not list 0x{ea:x}")));
					}
					held.retain(|holder| holder != from && holder != folder);
					if folder != "/" {
						held.push(folder.clone());
					}
				}
				DisasmReply::Mutation(MutationResult {
					ea:          None,
					summary:     String::new(),
					invalidated: vec![InvalidationScope::Folders],
				})
			},
			DisasmOp::EaInfo { ea } => {
				let holder = self
					.functions
					.iter()
					.find(|f| (f.ea..f.end_ea).contains(ea));
				DisasmReply::EaInfo(EaInfo {
					ea: *ea,
					seg: ".text".into(),
					func_name: holder.map(|f| f.name.clone()),
					func_ea: holder.map(|f| f.ea),
					..EaInfo::default()
				})
			},
			DisasmOp::LinearMetrics => DisasmReply::LinearMetrics(LinearMetrics::default()),
			_ => return Err(DisasmError::Worker("not in the fixture".into())),
		})
	}
}
