//! The folder's rows: 56px, the name over one fact, a status letter
//! chip, a chevron on folders (files-browse-03).
//!
//! ```text
//! div.fb-row[role=listitem]   (.m/.a/.c/.u: the status tone; .ig ignored;
//!                              .on: the file open in the tab; .pk picked)
//!   div.fb-slide              what a swipe moves (gesture.rs)
//!     span.fb-ck              the select check (selecting)
//!     span.fb-ic              the entry's icon
//!     span.fb-tx
//!       span.fb-n             the name (its extension dimmer)
//!       span.fb-sb            the fact: `+18 −6`, `5 changed · 76 items`, `ignored`
//!     span.fb-tr              the letter chip (M A D ? !), a folder's ●N, the chevron
//! ```
//!
//! The folder's rows are a virtual list over [`Entry`]s rebuilt when the
//! tree, the repository's status, the view settings or the page's marks
//! change; mounted rows refill in place.

use std::{collections::HashMap, ops::Range};

use stencil_files::{
	kind::FileKind,
	listing::Flags,
	model::{Load, NodeIx},
	proto::listing_error_message,
	status::Status,
};
use stencil_git::{model::Change, repos::Place};
use stencil_icons::{Entry as IconEntry, Icon as FileIcon};
use stencil_kit::{InlineEditAction, InlineSelection};
use stencil_ui::{Document, NodeId, RetainedComponent, Tag, ui};
use tern_icons::Icon;

type InlineEditField = stencil_kit::InlineEdit<()>;

use super::{Sort, gesture::Target};
use crate::{filetree, session::Session, view::Tern};

/// One entry of the folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
	/// Its node in the root's tree.
	pub node:    NodeIx,
	/// Its name.
	pub name:    String,
	/// Its path relative to the root.
	pub rel:     Vec<u8>,
	/// A folder.
	pub dir:     bool,
	/// Ignored by git (dimmed).
	pub ignored: bool,
	/// Executable.
	pub exec:    bool,
	/// Its status (a folder's: the strongest under it).
	pub status:  Status,
	/// The letter chip: the letter and its tone.
	pub chip:    Option<(&'static str, &'static str)>,
	/// The line under the name.
	pub fact:    Fact,
}

/// What a row's fact line says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fact {
	/// A folder: its changed files and its entries, once listed.
	Folder {
		/// Changed files under it.
		changed: usize,
		/// Entries in it, once listed.
		items:   Option<usize>,
	},
	/// A changed file's lines.
	Lines(u32, u32),
	/// A new, untracked file.
	New,
	/// Ignored by git.
	Ignored,
	/// What it is (`source`, `markdown`…).
	Kind(&'static str),
	/// Why it can't be listed.
	Error(String),
}

/// What git says about a root-relative path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct GitFact {
	/// Added and removed lines, both sides.
	pub lines: Option<(u32, u32)>,
	/// The chip.
	pub chip:  Option<(&'static str, &'static str)>,
	/// Untracked.
	pub new:   bool,
}

/// The repository's working tree by root-relative path, and every changed
/// path (for folder counts).
#[derive(Default)]
pub(super) struct Git {
	/// Each changed file's facts.
	pub files: HashMap<String, GitFact>,
}

impl Git {
	/// Reads `repo`'s working tree, paths made relative to the files root.
	fn read(session: &Session, repo: Option<&Place>, prefix: Option<&str>) -> Self {
		let Some((repo, prefix)) = repo.and_then(|r| Some((session.repos.get(r)?, prefix?))) else {
			return Self::default();
		};
		let mut files = HashMap::new();
		for f in &repo.snap.working.files {
			let Some(rel) = f.path.strip_prefix(prefix) else {
				continue;
			};
			let mut lines = None::<(u32, u32)>;
			for (a, d) in [f.unstaged_stat, f.staged_stat].into_iter().flatten() {
				let (aa, dd) = lines.unwrap_or_default();
				lines = Some((aa + a, dd + d));
			}
			let new = f.unstaged == Some(Change::Untracked);
			files.insert(rel.to_owned(), GitFact { lines, chip: chip_of(f), new });
		}
		Self { files }
	}

	/// Changed files under folder `rel` (root-relative, `/`-joined).
	pub fn under(&self, rel: &str) -> usize {
		if rel.is_empty() {
			return self.files.len();
		}
		self
			.files
			.keys()
			.filter(|p| p.len() > rel.len() && p.starts_with(rel) && p.as_bytes()[rel.len()] == b'/')
			.count()
	}
}

/// A working file's letter chip.
pub(super) fn chip_of(f: &stencil_git::model::WorkingFile) -> Option<(&'static str, &'static str)> {
	if f.conflict.is_some()
		|| f.unstaged == Some(Change::Conflicted)
		|| f.staged == Some(Change::Conflicted)
	{
		return Some(("!", "c"));
	}
	Some(match f.unstaged.or(f.staged)? {
		Change::Untracked => ("?", "u"),
		Change::Added | Change::Copied => ("A", "a"),
		Change::Deleted => ("D", "d"),
		Change::Renamed => ("R", "m"),
		Change::TypeChanged => ("T", "m"),
		Change::Modified => ("M", "m"),
		Change::Conflicted => ("!", "c"),
	})
}

/// The chip a status alone gives (no repository read yet).
const fn status_chip(status: Status) -> Option<(&'static str, &'static str)> {
	match status {
		Status::Clean => None,
		Status::Untracked => Some(("?", "u")),
		Status::Staged => Some(("A", "a")),
		Status::Modified => Some(("M", "m")),
		Status::Conflicted => Some(("!", "c")),
	}
}

/// A clean file's kind word.
const fn kind_word(kind: FileKind) -> &'static str {
	match kind {
		FileKind::Folder => "folder",
		FileKind::Code => "source",
		FileKind::Markdown => "markdown",
		FileKind::Data => "config",
		FileKind::Lock => "lock file",
		FileKind::Image => "image",
		FileKind::Model => "3D model",
		FileKind::Archive => "archive",
		FileKind::Script => "script",
		FileKind::Docker => "docker",
		FileKind::Build => "build file",
		FileKind::Node => "package",
		FileKind::Git => "git config",
		FileKind::Text => "text",
		FileKind::Font => "font",
		FileKind::Other => "file",
	}
}

/// `dir` joined with `name`.
pub(super) fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
	let mut rel = Vec::with_capacity(dir.len() + 1 + name.len());
	rel.extend_from_slice(dir);
	if !dir.is_empty() {
		rel.push(b'/');
	}
	rel.extend_from_slice(name);
	rel
}

/// The folder's entries: shown ones in the page's order, with their git
/// facts.
fn build(session: &Session, p: &super::Page, git: &Git) -> Vec<Entry> {
	let Some(root) = session.files.root() else {
		return Vec::new();
	};
	let tree = &root.tree;
	let node = if p.dir.is_empty() {
		tree.root()
	} else {
		match tree.resolve(&p.dir) {
			Some(n) => n,
			None => return Vec::new(),
		}
	};
	if !tree.is_live(node) || !tree.kind(node).is_dir() || tree.load(node) != Load::Loaded {
		return Vec::new();
	}
	let view = filetree::view_of(session);
	let mut out = Vec::with_capacity(tree.kids(node).len());
	for &kid in tree.kids(node) {
		if !view.shows(tree, kid) {
			continue;
		}
		let raw = tree.name(kid);
		let rel = join(&p.dir, raw);
		let dir = tree.kind(kid).is_dir();
		let flags = tree.flags(kid);
		let ignored = flags.has(Flags::IGNORED);
		let exec = flags.has(Flags::EXEC);
		let rel_s = String::from_utf8_lossy(&rel);
		let status = if dir {
			tree.aggregate(kid)
		} else {
			tree.status(kid)
		};
		let gf = git.files.get(rel_s.as_ref()).copied();
		let fact = if let Some(err) = tree.error(kid) {
			Fact::Error(listing_error_message(err).into_owned())
		} else if ignored {
			Fact::Ignored
		} else if dir {
			let items = (tree.load(kid) == Load::Loaded).then(|| {
				tree
					.kids(kid)
					.iter()
					.filter(|&&k| view.shows(tree, k))
					.count()
			});
			Fact::Folder { changed: git.under(&rel_s), items }
		} else {
			match gf {
				Some(g) if g.new => Fact::New,
				Some(GitFact { lines: Some((a, d)), .. }) => Fact::Lines(a, d),
				_ => Fact::Kind(kind_word(FileKind::of(raw, false, exec))),
			}
		};
		let chip = if dir {
			None
		} else {
			gf.and_then(|g| g.chip).or_else(|| status_chip(status))
		};
		out.push(Entry {
			node: kid,
			name: String::from_utf8_lossy(raw).into_owned(),
			rel,
			dir,
			ignored,
			exec,
			status,
			chip,
			fact,
		});
	}
	match p.sort {
		Sort::Name => {},
		Sort::Kind => out.sort_by(|a, b| {
			b.dir
				.cmp(&a.dir)
				.then_with(|| ext(&a.name).cmp(ext(&b.name)))
				.then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
		}),
		Sort::Changes => out.sort_by_key(|e| e.status == Status::Clean),
	}
	out
}

/// A name's extension (empty without one).
fn ext(name: &str) -> &str {
	match name.rfind('.') {
		Some(0) | None => "",
		Some(i) => &name[i + 1..],
	}
}

/// What icon a row displays.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RowIcon {
	Entry(String, bool, bool),
	Branch { current: bool },
	Remote,
	Stash,
}

/// What a row's title (`span.fb-n`) displays.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RowTitle {
	File { name: String, dir: bool },
	Marked { name: String, query: String },
	Prefix { prefix: String, leaf: String },
	Plain(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum NamePartKind {
	Text,
	Ext,
	Mark,
	Dim,
}

struct RowTitleView;

impl RetainedComponent for RowTitleView {
	type Action = std::convert::Infallible;
	type Props<'a> = &'a RowTitle;
	type State = ();

	fn mount(doc: &mut Document, parent: NodeId, props: &RowTitle) -> (NodeId, ()) {
		let root = doc.create(Tag::Span);
		doc.add_class(root, "fb-n");
		doc.append(parent, root);
		reconcile_title(doc, root, props);
		(root, ())
	}

	fn patch(doc: &mut Document, root: NodeId, _: &mut (), props: &RowTitle) {
		reconcile_title(doc, root, props);
	}
}

fn title_parts(title: &RowTitle) -> Vec<(NamePartKind, String)> {
	match title {
		RowTitle::File { name, dir } => match (*dir, name.rfind('.')) {
			(false, Some(i)) if i > 0 => vec![
				(NamePartKind::Text, name[..i].to_owned()),
				(NamePartKind::Ext, name[i..].to_owned()),
			],
			_ => vec![(NamePartKind::Text, name.clone())],
		},
		RowTitle::Marked { name, query } => marked_parts(name, query),
		RowTitle::Prefix { prefix, leaf } => {
			let mut out = Vec::with_capacity(2);
			if !prefix.is_empty() {
				out.push((NamePartKind::Dim, prefix.clone()));
			}
			out.push((NamePartKind::Text, leaf.clone()));
			out
		},
		RowTitle::Plain(s) => vec![(NamePartKind::Text, s.clone())],
	}
}

/// The bytes of `name` whose [`stencil_i18n::search_key`] form covers the
/// bytes `folded` of its key: folding can change a character's length.
fn unfolded(name: &str, folded: Range<usize>) -> Range<usize> {
	let mut at = 0;
	let mut start = None;
	for (i, c) in name.char_indices() {
		if at >= folded.end {
			return start.unwrap_or(i)..i;
		}
		at += stencil_i18n::search_lowercase(c)
			.map(char::len_utf8)
			.sum::<usize>();
		if at > folded.start && start.is_none() {
			start = Some(i);
		}
	}
	start.unwrap_or(name.len())..name.len()
}

fn marked_parts(name: &str, query: &str) -> Vec<(NamePartKind, String)> {
	let lower = stencil_i18n::search_key(name);
	let ql = stencil_i18n::search_key(query);
	let leaf_q = ql.rsplit('/').next().unwrap_or(&ql);
	if let Some(at) = lower.find(leaf_q).filter(|_| !leaf_q.is_empty()) {
		let hit = unfolded(name, at..at + leaf_q.len());
		let mut out = Vec::new();
		if hit.start > 0 {
			out.push((NamePartKind::Text, name[..hit.start].to_owned()));
		}
		out.push((NamePartKind::Mark, name[hit.clone()].to_owned()));
		if hit.end < name.len() {
			out.push((NamePartKind::Text, name[hit.end..].to_owned()));
		}
		return out;
	}
	let mut out = Vec::new();
	let mut want = leaf_q.chars().peekable();
	let mut plain = String::new();
	for c in name.chars() {
		let mut hit = false;
		for l in stencil_i18n::search_lowercase(c) {
			hit |= want.next_if_eq(&l).is_some();
		}
		if hit {
			if !plain.is_empty() {
				out.push((NamePartKind::Text, std::mem::take(&mut plain)));
			}
			out.push((NamePartKind::Mark, c.to_string()));
		} else {
			plain.push(c);
		}
	}
	if !plain.is_empty() {
		out.push((NamePartKind::Text, plain));
	}
	out
}

fn reconcile_title(doc: &mut Document, host: NodeId, title: &RowTitle) {
	let parts = title_parts(title);
	doc.reconcile_children(
		host,
		parts
			.iter()
			.enumerate()
			.map(|(i, (kind, text))| (host, (i, *kind), text.as_str())),
		|doc, parent, &(_, kind), text| {
			let n = match kind {
				NamePartKind::Text => doc.create_text(text),
				NamePartKind::Ext => {
					let s = doc.create(Tag::Span);
					doc.add_class(s, "ext");
					doc.append_text(s, text);
					s
				},
				NamePartKind::Mark => {
					let m = doc.create(Tag::Mark);
					doc.append_text(m, text);
					m
				},
				NamePartKind::Dim => {
					let s = doc.create(Tag::Span);
					doc.add_class(s, "dim");
					doc.append_text(s, text);
					s
				},
			};
			doc.append(parent, n);
			n
		},
		|doc, node, _, text| doc.set_text(node, text),
	);
}

/// What a row's fact line (`span.fb-sb`) displays.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RowSub {
	Fact(Fact),
	Changed { dir: String, new: bool, stat: Option<(u32, u32)>, kind: String },
	Text(String),
}

struct FactLineView;

impl RetainedComponent for FactLineView {
	type Action = std::convert::Infallible;
	type Props<'a> = &'a RowSub;
	type State = ();

	fn mount(doc: &mut Document, parent: NodeId, props: &RowSub) -> (NodeId, ()) {
		let root = doc.create(Tag::Span);
		doc.add_class(root, "fb-sb");
		doc.append(parent, root);
		reconcile_sub(doc, root, props);
		(root, ())
	}

	fn patch(doc: &mut Document, root: NodeId, _: &mut (), props: &RowSub) {
		reconcile_sub(doc, root, props);
	}
}

fn sub_parts(sub: &RowSub) -> Vec<(&'static str, String)> {
	let mut out = Vec::new();
	match sub {
		RowSub::Fact(Fact::Folder { changed, items }) => {
			if *changed > 0 {
				out.push((
					"w",
					stencil_i18n::tr!(
						"files_carly.files_phone_rows.changed_changed",
						changed = stencil_i18n::Arg::display(changed)
					),
				));
			}
			if let Some(n) = items {
				if *changed > 0 {
					out.push(("", String::from(" · ")));
				}
				out.push(("", count(*n, "item", "items")));
			}
		},
		RowSub::Fact(Fact::Lines(a, d)) => {
			out.push(("a", format!("+{a}")));
			out.push(("", String::from(" ")));
			out.push(("d", format!("−{d}")));
		},
		RowSub::Fact(Fact::New) => {
			out.push((
				"",
				stencil_i18n::tr!("files_carly.files_phone_rows.new_untracked").into_owned(),
			));
		},
		RowSub::Fact(Fact::Ignored) => {
			out.push(("", stencil_i18n::tr!("files_carly.files_phone_rows.ignored").into_owned()));
		},
		RowSub::Fact(Fact::Kind(word)) => {
			out.push(("", (*word).to_owned()));
		},
		RowSub::Fact(Fact::Error(e)) => {
			out.push(("d", e.clone()));
		},
		RowSub::Changed { dir, new, stat, kind } => {
			if !dir.is_empty() {
				out.push(("dd", format!("{dir}/")));
				out.push(("", String::from(" · ")));
			}
			if *new {
				out.push((
					"",
					stencil_i18n::tr!("files_carly.files_phone_changed.new_untracked").into_owned(),
				));
			} else if let Some((a, d)) = stat {
				out.push(("a", format!("+{a}")));
				out.push(("", String::from(" ")));
				out.push(("d", format!("−{d}")));
			} else {
				out.push(("", kind.clone()));
			}
		},
		RowSub::Text(s) => {
			if !s.is_empty() {
				out.push(("", s.clone()));
			}
		},
	}
	out
}

fn reconcile_sub(doc: &mut Document, host: NodeId, sub: &RowSub) {
	let parts = sub_parts(sub);
	doc.reconcile_children(
		host,
		parts
			.iter()
			.enumerate()
			.map(|(i, (class, text))| (host, (i, *class), text.as_str())),
		|doc, parent, &(_, class), text| {
			let n = if class.is_empty() {
				doc.create_text(text)
			} else {
				let s = doc.create(Tag::Span);
				doc.add_class(s, class);
				doc.append_text(s, text);
				s
			};
			doc.append(parent, n);
			n
		},
		|doc, node, _, text| doc.set_text(node, text),
	);
}

/// Trailing chips/badges on a phone row (`span.fb-tr`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct RowTrail {
	pub chip:   Option<(&'static str, &'static str)>,
	pub rolled: usize,
	pub chev:   bool,
	pub kbd:    Option<String>,
	pub abn:    Option<(u32, u32)>,
}

/// Props shared by the folder, Changed, Search and Branches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ListRowProps {
	pub target:     Target,
	pub aria_label: String,
	pub data_name:  Option<String>,
	pub classes:    Vec<&'static str>,
	pub picked:     Option<bool>,
	pub icon:       RowIcon,
	pub title:      RowTitle,
	pub sub:        RowSub,
	pub trail:      RowTrail,
}

pub(super) struct PhoneListRow;

impl RetainedComponent for PhoneListRow {
	type Action = std::convert::Infallible;
	type Props<'a> = &'a ListRowProps;
	type State = ();

	fn mount(doc: &mut Document, parent: NodeId, props: &ListRowProps) -> (NodeId, ()) {
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		render_row(doc, root, props, None);
		(root, ())
	}

	fn patch(doc: &mut Document, root: NodeId, _: &mut (), props: &ListRowProps) {
		render_row(doc, root, props, None);
	}
}

fn render_row(
	doc: &mut Document,
	node: NodeId,
	p: &ListRowProps,
	rename: Option<&super::acts::Rename>,
) {
	super::gesture::bind_doc(doc, node);
	doc.set_state(node, p.target.clone());
	let mut msg = NodeId::default();
	ui!(patch doc, node =>
		<div class="fb-row tp-press" role="listitem" tabindex="0"
			class:m={p.classes.contains(&"m")} class:a={p.classes.contains(&"a")}
			class:c={p.classes.contains(&"c")} class:u={p.classes.contains(&"u")}
			class:cur={p.classes.contains(&"cur")} class:top={p.classes.contains(&"top")}
			class:on={p.classes.contains(&"on")} class:ig={p.classes.contains(&"ig")}
			class:dir={p.classes.contains(&"dir")}
			class:sel={p.picked.is_some()} class:pk={p.picked == Some(true)}
			class:renaming={rename.is_some()}
			aria-label={p.aria_label.as_str()} data-name={p.data_name.as_deref()}>
			<div class="fb-slide">
				if let Some(on) = p.picked {
					<span class="fb-ck" aria-hidden="true">
						if on {
							<Icon props={Icon::Check}/>
						}
					</span>
				}
				<span class="fb-ic" aria-hidden="true">
					match &p.icon {
						RowIcon::Entry(name, dir, exec) => {
							<FileIcon props={FileIcon::for_entry(
								name,
								if *dir {
									IconEntry::Folder { open: false }
								} else {
									IconEntry::File { exec: *exec }
								},
							)}/>
						},
						RowIcon::Branch { current: true } => {
							<span class="fb-check"><Icon props={Icon::Check}/></span>
						},
						RowIcon::Branch { current: false } => <Icon props={Icon::Branch}/>,
						RowIcon::Remote => <Icon props={Icon::Globe}/>,
						RowIcon::Stash => <Icon props={Icon::Stash}/>,
					}
				</span>
				<span class="fb-tx">
					if let Some(edit) = rename {
						<InlineEditField props={InlineEditField::default()
							.value(edit.value.clone())
							.label(stencil_i18n::tr!(
								"files_carly.files_phone_acts.rename_value",
								value = stencil_i18n::Arg::display(&edit.value)
							))
							.class("fb-rn")
							.selection(if edit.dir {
								InlineSelection::All
							} else {
								InlineSelection::Stem
							})}
							class:bad={!edit.is_ok()}
							on:action={|doc, node, act: &InlineEditAction| {
								doc.emit(node, super::PhoneAction::Rename(act.clone()));
								true
							}}/>
					} else {
						<RowTitleView props={&p.title}/>
						<FactLineView props={&p.sub}/>
					}
				</span>
				<span class="fb-tr">
					if let Some((letter, tone)) = p.trail.chip {
						<span class={format!("fb-st {tone}")}>{letter}</span>
					}
					if p.trail.rolled > 0 {
						<span class="fb-roll">{format!("●{}", p.trail.rolled)}</span>
					}
					if p.trail.chev {
						<span class="fb-chev" aria-hidden="true"><Icon props={Icon::ChevR}/></span>
					}
					if let Some(kbd) = &p.trail.kbd {
						<span class="fb-kbd">{kbd.as_str()}</span>
					}
					if let Some((a, b)) = p.trail.abn {
						<span class="fb-abn">{format!("↑{a} ↓{b}")}</span>
					}
				</span>
			</div>
			if rename.is_some() {
				<div ref={&mut msg} class="fb-rn-msg" role="alert"/>
			}
		</div>
	);
	if let Some(edit) = rename {
		patch_rename_msg(doc, msg, Some((&edit.value, edit.problem.as_deref())));
	}
}

fn patch_rename_msg(doc: &mut Document, msg: NodeId, rename: Option<(&str, Option<&str>)>) {
	let value = rename.map_or("", |(v, _)| v);
	let problem = rename.and_then(|(_, p)| p);
	ui!(patch doc, msg =>
		<div class="fb-rn-msg" role="alert" hidden={problem.is_none()}>
			match problem {
				None => {},
				Some("taken") => {
					{stencil_i18n::tr!("files_carly.files_phone_acts.there_s_already_a")}
					<code>{value}</code>
					{stencil_i18n::tr!("files_carly.files_phone_acts.here")}
				},
				Some(text) => { {text} },
			}
		</div>
	);
}

/// Rebuilds the folder's entries when anything they show changed and
/// refills the mounted rows; the folder's rows show in the All scope.
pub(super) fn sync(app: &mut Tern, repo: Option<&Place>) {
	let items = super::items_node(app);
	if items == NodeId::default() {
		return;
	}
	// Only the directory model is expensive. Selection, open markers and
	// editing are viewport inputs; none rebuilds a large directory.
	let p = &app.tree.phone;
	let revision = (
		app.session
			.files
			.root()
			.map(|r| (r.tree.generation(), r.repaint)),
		p.dir.clone(),
		p.sort,
		filetree::view_of(&app.session),
		repo.cloned(),
		app.session.repos.version,
		stencil_i18n::revision(),
	);
	let prefix = repo.and_then(|repo| super::repo_prefix(app, repo));
	let session = &app.session;
	let page = &mut app.tree.phone;
	if app.ui.memo::<Entry, _>(items, revision, |_, _| {
		let git = Git::read(session, repo, prefix.as_deref());
		page.list = build(session, page, &git);
		if page
			.rename
			.as_ref()
			.is_some_and(|r| !page.list.iter().any(|e| e.rel == r.rel))
		{
			page.rename = None;
		}
	}) {
		super::prefetch(app);
	}
	let len = app.tree.phone.list.len();
	app.ui
		.set_uniform_items_css(items, stencil_ui::ItemSelection::Widget, len, super::ROW);
	refill(app);
	if let Some(flash) = app.tree.phone.flash.take() {
		flash_row(app, flash);
	}
	// A file just created opens once it lists (its row flashed first).
	let p = &mut app.tree.phone;
	if let Some(rel) = p
		.fresh
		.take_if(|rel| p.list.iter().any(|e| e.rel == *rel && !e.dir))
	{
		let root = app.tree.phone.root;
		app.ui.after_for(root, 400.0, move |doc| {
			doc.emit(root, super::PhoneAction::OpenFreshFile(rel));
		});
	}
}

/// Refills every mounted folder row.
pub(super) fn refill(app: &mut Tern) {
	let items = super::items_node(app);
	if items == NodeId::default() {
		return;
	}
	let root = app.session.files.root();
	let active = app
		.session
		.active_file()
		.and_then(|f| filetree::under_root(root?, f.host, &f.path));
	let p = &app.tree.phone;
	let domain = stencil_hash::hash(&p.key);
	let editing = p
		.rename
		.as_ref()
		.and_then(|edit| p.list.iter().position(|e| e.rel == edit.rel));
	app.ui.pin_item(items, editing);
	super::super::rows::project(
		&mut app.ui,
		items,
		|i| (domain, stencil_hash::hash(&p.list[i].rel)),
		|doc, node, i| {
			let e = &p.list[i];
			let on = active.as_deref() == Some(e.rel.as_slice())
				|| p.mark.as_deref() == Some(e.rel.as_slice());
			let picked = p
				.picked
				.as_ref()
				.map(|selection| selection.contains(&e.rel));
			let rename = p.rename.as_ref().filter(|r| r.rel == e.rel);
			let mut label = e.name.clone();
			if e.dir {
				label.push_str(", folder");
			}
			if e.status != Status::Clean {
				label.push_str(", ");
				label.push_str(&e.status.localized_word());
			}
			if on {
				label.push_str(", open");
			}
			let mut classes = Vec::new();
			if let Some((_, tone)) = e.chip {
				classes.push(if tone == "d" { "c" } else { tone });
			}
			if e.ignored {
				classes.push("ig");
			}
			if on {
				classes.push("on");
			}
			if e.dir {
				classes.push("dir");
			}
			render_row(
				doc,
				node,
				&ListRowProps {
					target: Target::Entry { rel: e.rel.clone(), dir: e.dir },
					aria_label: label,
					data_name: Some(e.name.clone()),
					classes,
					picked,
					icon: RowIcon::Entry(e.name.clone(), e.dir, e.exec),
					title: RowTitle::File { name: e.name.clone(), dir: e.dir },
					sub: RowSub::Fact(e.fact.clone()),
					trail: RowTrail {
						chip: e.chip,
						rolled: match e.fact {
							Fact::Folder { changed, .. } => changed,
							_ => 0,
						},
						chev: e.dir,
						..RowTrail::default()
					},
				},
				rename,
			);
		},
	);
}

/// `1 item`, `3 items`.
pub(super) fn count(n: usize, one: &str, many: &str) -> String {
	if n == 1 {
		format!("1 {one}")
	} else {
		format!("{n} {many}")
	}
}

/// Flashes the row of `rel` (accent 12% → 0 over .6s), the one a pop came
/// back from.
fn flash_row(app: &mut Tern, rel: Vec<u8>) {
	let Some(i) = app.tree.phone.list.iter().position(|e| e.rel == rel) else {
		return;
	};
	let items = super::items_node(app);
	if items == NodeId::default() {
		return;
	}
	app.ui.after_layout(items, move |doc| {
		if doc.contains(items) && i < doc.items_len(items) {
			doc.reveal_item(items, i, stencil_ui::ScrollBlock::Nearest);
			doc.emit(items, super::PhoneAction::FlashRow(rel));
		}
	});
}

/// Resolve the entry again after layout: a watcher may have reordered it.
pub(super) fn trigger_flash(app: &mut Tern, rel: &[u8]) {
	let Some(i) = app.tree.phone.list.iter().position(|e| e.rel == rel) else {
		return;
	};
	let items = super::items_node(app);
	refill(app);
	let Some(node) = app.ui.item_element(items, i) else {
		return;
	};
	app.ui.remove_class(node, "fb-flash");
	app.ui.after_layout(node, move |doc| {
		if doc.contains(node) {
			doc.add_class(node, "fb-flash");
			doc.after_for(node, 700.0, move |doc| {
				if doc.contains(node) {
					doc.remove_class(node, "fb-flash");
				}
			});
		}
	});
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_folder_counts_the_changes_under_it_alone() {
		let mut git = Git::default();
		for p in ["src/a.rs", "src/view/b.rs", "srcs/c.rs", "d.rs"] {
			git.files.insert(p.to_owned(), GitFact::default());
		}
		assert_eq!(git.under("src"), 2);
		assert_eq!(git.under("src/view"), 1);
		assert_eq!(git.under(""), 4);
		assert_eq!(git.under("lib"), 0);
	}

	#[test]
	fn a_search_marks_the_word_where_folding_changes_its_length() {
		let marked = |name: &str, query: &str| -> String {
			marked_parts(name, query)
				.into_iter()
				.map(|(kind, text)| match kind {
					NamePartKind::Mark => format!("[{text}]"),
					NamePartKind::Text | NamePartKind::Ext | NamePartKind::Dim => text,
				})
				.collect()
		};
		stencil_i18n::with_locale(stencil_i18n::Locale::parse("tr").unwrap(), || {
			assert_eq!(marked("kış ışık.txt", "IŞIK"), "kış [ışık].txt");
			assert_eq!(marked("İmleç.txt", "imleç"), "[İmleç].txt");
		});
		stencil_i18n::with_locale(stencil_i18n::Locale::parse("en").unwrap(), || {
			assert_eq!(marked("İ Log.txt", "log"), "İ [Log].txt");
			assert_eq!(marked("aİb", "i"), "a[İ]b");
			assert_eq!(marked("İzmir", "İr"), "[İ]zmi[r]");
		});
	}

	#[test]
	fn names_join_under_their_folder() {
		assert_eq!(join(b"", b"a.rs"), b"a.rs");
		assert_eq!(join(b"src", b"a.rs"), b"src/a.rs");
		assert_eq!(ext(".env"), "");
		assert_eq!(ext("a.tar.gz"), "gz");
	}
}
