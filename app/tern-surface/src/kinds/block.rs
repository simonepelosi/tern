//! The `block` kind (`docs/src/elements/work.md`): one shell command's
//! output, diverted from the grid and read by a lens.
//!
//! Props: `cmd` (the line as typed), `line` (the recognized line), `cwd`,
//! `lens` (the lens id, `git.log`), `state` (`running`/`done`), `exit` and
//! `took` (ms) once done. Children: `native` (the lens's view, absent until it
//! has one) and `raw` (an `ansi` node with the captured output).
//!
//! The block shows `native` when there is one and the host's "Native command
//! output" setting is on ([`crate::Env::native_output`]), else `raw`. The
//! user's Native/Raw pick overrides that per block: a view-local choice
//! remembered in [`Local::raw`](crate::view::Local::raw) by the node's
//! sibling-scoped `key` (else id), which the setting changing leaves alone. No
//! program listens to a finished command, so nothing here sends events. Only
//! the shown child is mounted; switching redraws the block ([`State::redraw`])
//! and mounts the other. Copy copies the raw output as plain text through the
//! `copy` action (the view resolves it with `Surface::block_text`); the raw
//! output's text also selects with the mouse like the grid's
//! ([`stencil_termview::mini`]).
//!
//! The block spans the pane from the prompt's left edge like the grid's
//! rows (its surface takes no chat skin, see `Env::chat`). The chrome stays
//! quiet so the block reads as command output: a faint
//! left edge (tinted while running and after a failed exit), a toolbar that
//! appears top-right on hover or keyboard focus (lens label, the
//! Native/Raw segmented control, Copy; on a block taller than the pane, at
//! the top of what shows) and a muted foot line with a
//! non-zero exit status and a duration over a second. The element carries
//! `data-role="lens.<id>"` (unless the node has a `role`) and
//! `data-state`, for sheets.
//!
//! The toolbar also holds the failed status as a pill (`✕ 101 · 1.4s · ⋯`,
//! `button.sf-block-fail[data-grid-menu]`), which only a touch host's sheet
//! shows (Tern's phone, in place of the foot and the hover): a tap on it
//! opens the grid's menu (`data-grid-menu`, `stencil_termview`). The
//! segmented control says which side is on (`data-on`, for a sliding thumb),
//! and a block the user switched carries `.sf-picked` (the body's
//! cross-fade).
//!
//! DOM: `div.sf-block[data-role][data-state](.failed)(.sf-picked) >
//! div.sf-block-bar > [span.sf-block-lens > (span.sf-block-ic + span.lbl),
//! button.sf-block-fail > (span.x + span.lbl + span.more),
//! div.sf-block-seg[data-on] > button.sf-block-opt × 2, button.sf-block-copy]
//! then div.sf-block-body (the shown child) and div.sf-block-foot >
//! [span.sf-badge + span.sf-block-took]`.

use stencil_i18n::tr;
use stencil_term::{Document, Kind, Node, surface::Derived};
use stencil_ui::{Document as UiDocument, EventKind, NodeId, Tag};
use tern_icons::Icon;

use crate::{
	clock::{self, Format},
	icons,
	kinds::chips,
	props::Props,
	view::{self, Cx, LocalKey, Mounted, Pass, State, local_key},
};

/// Id of the child holding the captured output.
const RAW: &str = "raw";
/// Commands run through these before the program.
const WRAPPERS: &[&str] = &[
	"sudo",
	"env",
	"time",
	"command",
	"nice",
	"nohup",
	"caffeinate",
	"npx",
	"bunx",
	"pnpx",
	"uvx",
	"pipx",
];
/// Programs whose first plain argument is a subcommand the label names.
const SUBCOMMANDS: &[&str] = &[
	"git",
	"gh",
	"jj",
	"cargo",
	"cango",
	"docker",
	"podman",
	"kubectl",
	"helm",
	"npm",
	"pnpm",
	"yarn",
	"bun",
	"go",
	"pip",
	"pip3",
	"uv",
	"brew",
	"terraform",
	"tofu",
	"swift",
	"systemctl",
	"aws",
	"gcloud",
	"az",
];
/// Durations up to this many ms go unmentioned.
const QUICK_MS: f64 = 1000.0;

/// A drawn block.
#[derive(Default)]
struct Block {
	/// The lens label (titled with the typed command).
	lens:   Option<NodeId>,
	/// The lens icon holder.
	icon:   Option<NodeId>,
	/// The lens label text.
	label:  Option<NodeId>,
	/// The failed status pill.
	fail:   Option<NodeId>,
	/// Its text.
	failed: Option<NodeId>,
	/// The Native/Raw control.
	seg:    Option<NodeId>,
	/// Its Native button.
	native: Option<NodeId>,
	/// Its Raw button.
	raw:    Option<NodeId>,
	/// The shown child's slot.
	body:   Option<NodeId>,
	/// The foot line.
	foot:   Option<NodeId>,
	/// The exit badge.
	exit:   Option<NodeId>,
	/// The duration.
	took:   Option<NodeId>,
	/// Where the local choice is remembered: sibling-scoped `key`, else id.
	key:    LocalKey<'static>,
	/// The icon shown.
	shown:  Option<Icon>,
	/// Whether a native view exists and the raw output shows, as drawn.
	drawn:  Option<(bool, bool)>,
	/// Props epoch last applied by [`chrome`].
	props:  Derived<()>,
}

/// Builds or patches a `block` node (see the module docs).
pub fn render(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, pass: Pass) {
	if pass.first {
		build(cx, node.id(), m);
	}
	let p = Props(node.props());
	let (raw, native) = parts(cx.doc(), node);
	let key = local_key(node);
	let show_raw = shows_raw(cx.st, &key, native, cx.env.native_output);
	let epoch = cx.doc().node_epoch(node);
	let force = cx.st.look.force;
	let props_due = {
		let b = m.state::<Block>();
		if force {
			b.props.clear();
		}
		if b.props.get(epoch).is_none() {
			b.props.set(epoch, ());
			true
		} else {
			false
		}
	};
	if props_due {
		chrome(cx.ui, m, p);
	}
	let el = m.el;
	let b = m.state::<Block>();
	b.key = key.into_owned();
	let drawn = (native.is_some(), show_raw);
	if b.drawn != Some(drawn) {
		b.drawn = Some(drawn);
		if let Some(seg) = b.seg {
			cx.ui.toggle_class(seg, "sf-hidden", native.is_none());
		}
		pressed(cx.ui, b, show_raw);
		cx.ui
			.set_attr(el, "data-view", if show_raw { "raw" } else { "native" });
	}
	let body = b.body;
	let shown: Vec<&str> = (if show_raw { raw } else { native }).into_iter().collect();
	m.kids = body.map_or_default(|body| cx.place_children(body, &shown));
	m.slot = body;
}

/// Block `node`'s raw output (`raw`, else its last `ansi` child) and its
/// native view (its other child), by id.
fn parts<'n>(doc: &Document, node: &'n Node) -> (Option<&'n str>, Option<&'n str>) {
	let kids = node.children();
	let raw = kids
		.iter()
		.map(|id| &**id)
		.find(|id| *id == RAW)
		.or_else(|| {
			kids
				.iter()
				.rev()
				.map(|id| &**id)
				.find(|id| doc.get(id).is_some_and(|n| n.kind() == Kind::Ansi))
		});
	let native = kids.iter().map(|id| &**id).find(|id| Some(*id) != raw);
	(raw, native)
}

/// Whether the block of local `key` with native view `native` shows its raw
/// output: it has no native view, the user picked Raw
/// ([`Local::raw`](crate::view::Local::raw)), or picked neither and
/// `native_output` ([`crate::Env::native_output`]) is off.
fn shows_raw(st: &State, key: &LocalKey<'_>, native: Option<&str>, native_output: bool) -> bool {
	native.is_none() || st.local.raw.get(key).copied().unwrap_or(!native_output)
}

/// The id of the native view block `node` shows, `None` while it shows its
/// raw output (as [`render`] draws it with `native_output`).
pub(crate) fn shown_native<'n>(
	st: &State,
	doc: &Document,
	node: &'n Node,
	native_output: bool,
) -> Option<&'n str> {
	let (_, native) = parts(doc, node);
	native.filter(|_| !shows_raw(st, &local_key(node), native, native_output))
}

/// Mounts the toolbar, body and foot, and hooks the toolbar's buttons.
fn build(cx: &mut Cx<'_>, id: &str, m: &mut Mounted) {
	let el = m.el;
	let phone = cx.env.phone;
	let ui = &mut *cx.ui;
	let bar = ui.create(Tag::Div);
	ui.add_class(bar, "sf-block-bar");
	// A floating bar on the prompt row: its tips open above it, never over
	// the output it acts on.
	ui.set_attr(bar, "data-tip-clear", "bar");
	ui.set_attr(bar, "data-tip-side", "above");
	ui.append(el, bar);
	let lens = ui.create(Tag::Span);
	ui.add_class(lens, "sf-block-lens");
	ui.append(bar, lens);
	let icon = ui.create(Tag::Span);
	ui.add_class(icon, "sf-block-ic");
	ui.set_attr(icon, "aria-hidden", "true");
	ui.append(lens, icon);
	let label = ui.create(Tag::Span);
	ui.add_class(label, "lbl");
	ui.append(lens, label);
	let fail = ui.create(Tag::Button);
	ui.add_class(fail, "sf-block-fail");
	ui.add_class(fail, "sf-hidden");
	ui.set_attr(fail, "data-grid-menu", "");
	ui.set_attr(fail, "title", tr!("block.command_failed"));
	ui.set_attr(fail, "aria-label", tr!("block.command_failed_more_actions"));
	ui.append(bar, fail);
	let x = ui.create(Tag::Span);
	ui.add_class(x, "x");
	ui.append_text(x, "✕");
	ui.append(fail, x);
	let failed = ui.create(Tag::Span);
	ui.add_class(failed, "lbl");
	ui.append(fail, failed);
	let more = ui.create(Tag::Span);
	ui.add_class(more, "more");
	ui.append_text(more, "· ⋯");
	ui.append(fail, more);
	let seg = ui.create(Tag::Div);
	ui.add_class(seg, "sf-block-seg");
	ui.set_attr(seg, "role", "group");
	ui.set_attr(seg, "aria-label", tr!("block.output"));
	ui.append(bar, seg);
	// A phone's options are glyphs (its header row stays compact), named
	// for assistive tech; the desktop's are words.
	let option =
		|ui: &mut UiDocument, text: &str, title: std::borrow::Cow<'static, str>, icon: Icon| {
			let button = ui.create(Tag::Button);
			ui.add_class(button, "sf-block-opt");
			ui.set_attr(button, "title", title);
			if phone {
				ui.set_attr(button, "aria-label", text.to_owned());
				chips::append_icon(ui, button, icon);
			} else {
				ui.append_text(button, text);
			}
			ui.append(seg, button);
			button
		};
	let native = option(ui, &tr!("block.native"), tr!("block.native_view"), Icon::Grid);
	let raw = option(ui, &tr!("block.raw"), tr!("block.raw_output"), Icon::Terminal);
	let copy = ui.create(Tag::Button);
	ui.add_class(copy, "sf-block-copy");
	ui.set_attr(copy, "title", tr!("block.copy_output"));
	ui.set_attr(copy, "aria-label", tr!("block.copy_output"));
	chips::append_icon(ui, copy, Icon::Copy);
	ui.append(bar, copy);
	let body = ui.create(Tag::Div);
	ui.add_class(body, "sf-block-body");
	ui.append(el, body);
	let foot = ui.create(Tag::Div);
	ui.add_class(foot, "sf-block-foot");
	ui.add_class(foot, "sf-hidden");
	ui.append(el, foot);
	let exit = ui.create(Tag::Span);
	ui.add_class(exit, "sf-badge");
	stencil_kit::Badge::new("").mount_into(ui, exit);
	ui.set_attr(exit, "data-tone", "error");
	ui.append(foot, exit);
	let took = ui.create(Tag::Span);
	ui.add_class(took, "sf-block-took");
	ui.append(foot, took);
	for (button, show_raw) in [(native, false), (raw, true)] {
		let id = id.to_owned();
		cx.on(button, EventKind::Click, move |st: &mut State, ui, ev| {
			ev.stop();
			choose(st, ui, &id, show_raw);
		});
	}
	let key = id.to_owned();
	cx.on(copy, EventKind::Click, move |st: &mut State, ui, ev| {
		ev.stop();
		view::run_action(st, ui, &key, "copy", ev);
	});
	m.state = Some(Box::new(Block {
		lens: Some(lens),
		icon: Some(icon),
		label: Some(label),
		fail: Some(fail),
		failed: Some(failed),
		seg: Some(seg),
		native: Some(native),
		raw: Some(raw),
		body: Some(body),
		foot: Some(foot),
		exit: Some(exit),
		took: Some(took),
		..Block::default()
	}));
}

/// Draws the props: role and state, the lens label, the exit badge and the
/// duration.
fn chrome(ui: &mut UiDocument, m: &mut Mounted, p: Props<'_>) {
	let el = m.el;
	let lens = p.str("lens").unwrap_or_default();
	let role = p
		.str("role")
		.map_or_else(|| format!("lens.{lens}"), str::to_owned);
	let icon = icons::for_role(&role);
	ui.set_attr(el, "data-role", role);
	ui.patch_attr(el, "data-cwd", p.str("cwd"));
	let running = p.str("state") == Some("running");
	ui.set_attr(el, "data-state", if running { "running" } else { "done" });
	let exit = p
		.get("exit")
		.and_then(serde_json::Value::as_i64)
		.filter(|&code| !running && code != 0);
	ui.toggle_class(el, "failed", exit.is_some());
	let took = p
		.num("took")
		.filter(|&ms| !running && ms > QUICK_MS)
		.map(|ms| clock::format(ms, Format::Short));
	let cmd = p.str("cmd").unwrap_or_default();
	let line = p
		.str("line")
		.filter(|l| !l.trim().is_empty())
		.unwrap_or(cmd);
	let b = m.state::<Block>();
	if let Some(label) = b.label {
		ui.set_text(label, &label_of(line));
	}
	if let Some(lens) = b.lens {
		ui.set_attr(lens, "title", cmd.to_owned());
	}
	if icon != b.shown
		&& let Some(holder) = b.icon
	{
		chips::set_icon(ui, holder, icon);
		b.shown = icon;
	}
	if let Some(badge) = b.exit {
		stencil_kit::Badge::new(
			&exit.map_or_else(String::new, |code| tr!("block.exit_code", code = code)),
		)
		.mount_into(ui, badge);
		ui.toggle_class(badge, "sf-hidden", exit.is_none());
	}
	if let Some(el) = b.took {
		ui.set_text(el, took.as_deref().unwrap_or(""));
		ui.toggle_class(el, "sf-hidden", took.is_none());
	}
	if let Some(foot) = b.foot {
		ui.toggle_class(foot, "sf-hidden", exit.is_none() && took.is_none());
	}
	if let (Some(fail), Some(text)) = (b.fail, b.failed) {
		let line = exit.map_or_else(String::new, |code| {
			took
				.as_ref()
				.map_or_else(|| code.to_string(), |took| format!("{code} · {took}"))
		});
		ui.set_text(text, &line);
		ui.toggle_class(fail, "sf-hidden", exit.is_none());
	}
}

/// Shows which of Native/Raw is on.
fn pressed(ui: &mut UiDocument, b: &Block, show_raw: bool) {
	if let Some(seg) = b.seg {
		ui.set_attr(seg, "data-on", if show_raw { "raw" } else { "native" });
	}
	for (button, on) in [(b.native, !show_raw), (b.raw, show_raw)] {
		if let Some(button) = button {
			ui.toggle_class(button, "on", on);
			ui.set_attr(button, "aria-pressed", if on { "true" } else { "false" });
		}
	}
}

/// The user picked Native (`show_raw` false) or Raw on block `id`: remembers
/// it, shows it on the control at once and redraws the block.
fn choose(st: &mut State, ui: &mut UiDocument, id: &str, show_raw: bool) {
	let Some(b) = st.nodes.get(id).and_then(|m| m.get::<Block>()) else {
		return;
	};
	if b.drawn.is_some_and(|(_, shown)| shown == show_raw) {
		return;
	}
	pressed(ui, b, show_raw);
	let key = b.key.clone();
	if let Some(m) = st.nodes.get(id) {
		ui.add_class(m.el, "sf-picked");
	}
	st.local.raw.insert(key, show_raw);
	st.redraw(id);
}

/// Whether `word` is a `NAME=value` assignment.
fn assignment(word: &str) -> bool {
	word.split_once('=').is_some_and(|(name, _)| {
		name
			.chars()
			.next()
			.is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
			&& name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
	})
}

/// The toolbar's name for command line `line`: the program, plus its
/// subcommand for programs that have them (`git log`, `docker compose`,
/// `ls`). Assignments, wrappers and their options before the program are
/// skipped.
fn label_of(line: &str) -> String {
	let mut words = line
		.split_whitespace()
		.skip_while(|w| assignment(w) || WRAPPERS.contains(w) || w.starts_with('-'));
	let Some(program) = words.next() else {
		return String::new();
	};
	let program = program.rsplit('/').next().unwrap_or(program);
	let sub = words.next().filter(|w| {
		SUBCOMMANDS.contains(&program)
			&& w.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
			&& w
				.chars()
				.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
	});
	match sub {
		Some(sub) => format!("{program} {sub}"),
		None => program.to_owned(),
	}
}

#[cfg(test)]
mod tests {
	use super::label_of;

	#[test]
	fn labels_name_the_program_and_its_subcommand() {
		assert_eq!(label_of("git log --oneline -n 5"), "git log");
		assert_eq!(label_of("docker compose ps"), "docker compose");
		assert_eq!(label_of("/usr/local/bin/cargo build --release"), "cargo build");
	}

	#[test]
	fn labels_skip_assignments_and_wrappers() {
		assert_eq!(label_of("GIT_PAGER=cat git status -sb"), "git status");
		assert_eq!(label_of("sudo -E env FOO=1 kubectl get pods"), "kubectl get");
		assert_eq!(label_of("npx tsc --noEmit"), "tsc");
	}

	#[test]
	fn labels_keep_arguments_of_programs_without_subcommands_out() {
		assert_eq!(label_of("ls -la src"), "ls");
		assert_eq!(label_of("cat README.md"), "cat");
		assert_eq!(label_of("git -C ../repo log"), "git");
		assert_eq!(label_of("go test ./..."), "go test");
		assert_eq!(label_of("   "), "");
	}
}
