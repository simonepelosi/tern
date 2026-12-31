//! Settings on the phone shell ([`crate::view::phone`]): what the kit's
//! stacked sheet ([`stencil_kit::prefs::set_stacked`]) leaves to Tern.
//!
//! - **The root list** ([`groups`]): Connections first — Computers and hosts
//!   (who is connected, a warn chip counting hosts that need you: a key to
//!   verify, a failed connection; [`nav_row`]) and Pair a computer, which opens
//!   the scanner ([`nav_group`]) — then the app's pages. Keyboard holds only
//!   the key row and the input method there: a phone has no keys to bind.
//! - **Feel** ([`feel`]): a switch flipped, a choice or a step taken tick
//!   (selection); a stepper stopping at its bound is a rigid impact.
//! - **Suggestions** for the text editors: [`suggest`] offers login shells for
//!   Shell or local subfolders for the Global start folder.
//! - **The edge pull**, Back's twin ([`mount`]): on a pushed page a finger from
//!   the left edge drags the page off to the right 1:1; past halfway (a light
//!   impact) or flung it goes back, short of it it springs home.

use stencil_kit::prefs::{self as kit, Feel};
use stencil_ui::{
	Document, Event, EventKind, NodeId, Tag,
	css::{Property as P, Transform},
	ui,
};
use tern_icons::Icon;

use super::{Page, TernPrefsModel};
use crate::{
	session::hosts::HostState,
	view::{
		Tern,
		edge_panel::Drag,
		touch::{self, Haptic},
	},
};

/// How far from the left edge a press pulls the page (px).
const EDGE: f32 = 20.0;
/// How fast a released pull must move to go back however far it went, or
/// to spring home however far (px/ms).
const FLING: f32 = 0.35;

/// The edge pull under way (stored on the sheet root).
#[derive(Default)]
struct Edge {
	/// The drag, while a finger pulls.
	drag: Option<Drag>,
	/// Whether it is past halfway (the impact plays once on the way).
	past: bool,
}

/// Listens on the sheet's root for the edge pull.
pub(super) fn mount(doc: &mut Document, prefs: kit::Prefs) {
	let root = prefs.root();
	doc.set_state(root, Edge::default());
	doc.on_capture_event(root, EventKind::PointerDown, move |doc, ev| edge_down(doc, prefs, ev));
	doc.on_event(root, EventKind::PointerMove, move |doc, ev| edge_move(doc, prefs, ev));
	doc.on_event(root, EventKind::PointerUp, move |doc, ev| edge_up(doc, prefs, ev));
	doc.on_event(root, EventKind::PointerCancel, move |doc, _| {
		if doc
			.state_mut::<Edge>(root)
			.and_then(|edge| edge.drag.take())
			.is_some()
		{
			home(doc, prefs);
		}
	});
}

/// A press near the left edge of a pushed page starts the pull.
fn edge_down(doc: &mut Document, prefs: kit::Prefs, ev: &mut Event) {
	let phone = super::with_model(doc, prefs, |m| m.phone);
	if !phone || ev.x > EDGE || prefs.listing(doc) || !prefs.query(doc).is_empty() {
		return;
	}
	let Some(scroll) = super::scroller(doc, prefs) else {
		return;
	};
	ev.prevent();
	ev.stop();
	doc.set_pointer_capture(ev.current);
	let width = doc.viewport.w.max(1.0);
	doc.set_state(prefs.root(), Edge {
		drag: Some(Drag::new(0.0, ev.x, width, ev.time)),
		past: false,
	});
	doc.remove_class(scroll, "tn-pf-home");
}

/// The finger moving: the page follows it.
fn edge_move(doc: &mut Document, prefs: kit::Prefs, ev: &mut Event) {
	let Some(edge) = doc.state_mut::<Edge>(prefs.root()) else {
		return;
	};
	let Some(mut drag) = edge.drag else {
		return;
	};
	drag.follow(ev.x, ev.time);
	edge.drag = Some(drag);
	let past = drag.at >= 0.5;
	let crossed = past && !edge.past;
	edge.past = past;
	if let Some(scroll) = super::scroller(doc, prefs) {
		doc.style(scroll)
			.set(P::Transform, Transform::translate_x(drag.at * drag.width));
	}
	if crossed {
		crate::view::defer(doc, |app| touch::haptic(app, Haptic::Light));
	}
}

/// The finger let go: past halfway or flung right, back; else home.
fn edge_up(doc: &mut Document, prefs: kit::Prefs, _: &mut Event) {
	let Some(drag) = doc
		.state_mut::<Edge>(prefs.root())
		.and_then(|edge| edge.drag.take())
	else {
		return;
	};
	if drag.settles_open(FLING) {
		if let Some(scroll) = super::scroller(doc, prefs) {
			doc.style(scroll).clear(P::Transform);
		}
		kit::back(doc, prefs);
	} else {
		home(doc, prefs);
	}
}

/// The page springs back home (`.tn-pf-home` runs the transition).
fn home(doc: &mut Document, prefs: kit::Prefs) {
	if let Some(scroll) = super::scroller(doc, prefs) {
		doc.add_class(scroll, "tn-pf-home");
		doc.style(scroll).clear(P::Transform);
	}
}

/// The phone's list: Connections (hosts), then the app's pages; in a
/// phone's browser, which draws no key row and keeps its input method,
/// Keyboard has nothing to set.
pub(super) fn groups() -> Vec<stencil_kit::prefs::Group<Page>> {
	use stencil_kit::prefs::Group;
	let app = Page::ALL
		.into_iter()
		.filter(|&p| p != Page::Hosts && !(cfg!(wasm) && p == Page::Keyboard))
		.collect();
	vec![
		Group::new(stencil_i18n::tr!("prefs.phone.connections"), vec![Page::Hosts]),
		Group::new(stencil_i18n::tr!("prefs.phone.app"), app),
	]
}

/// A list row was built: Hosts reads as Computers and hosts, with who is
/// connected under it and a chip counting the hosts that need you.
pub(super) fn nav_row(doc: &mut Document, model: &TernPrefsModel, page: Page, row: NodeId) {
	if page != Page::Hosts {
		return;
	}
	let hosts = &model.hosts;
	let connected: Vec<&str> = hosts
		.iter()
		.filter(|h| h.state == HostState::Connected && !(h.local && cfg!(not(hosts))))
		.map(|h| h.name.as_str())
		.collect();
	let verify = hosts
		.iter()
		.filter(|h| matches!(h.state, HostState::Verify(_)))
		.count();
	let failed = hosts
		.iter()
		.filter(|h| matches!(h.state, HostState::Failed(_)))
		.count();
	let sub = match connected.as_slice() {
		[] => stencil_i18n::tr!("prefs.phone.no_computer_connected").into_owned(),
		names => stencil_i18n::tr!("prefs.phone.hosts_connected", names = names.join(", ")),
	};
	let chip = if verify > 0 {
		Some((stencil_i18n::tr!("prefs.phone.verify_to_verify", verify = verify), "warn"))
	} else if failed > 0 {
		Some((stencil_i18n::tr!("prefs.phone.failed_not_connected", failed = failed), "bad"))
	} else {
		None
	};
	for n in doc.query_all(".lbl").unwrap_or_default() {
		if doc.ancestors(n).any(|a| a == row) {
			doc.set_text(n, &stencil_i18n::tr!("prefs.phone.computers_and_hosts"));
		}
	}
	for n in doc.query_all(".pf-sub").unwrap_or_default() {
		if doc.ancestors(n).any(|a| a == row) {
			doc.set_text(n, &sub);
		}
	}
	doc.set_attr(row, "aria-label", stencil_i18n::tr!("prefs.phone.computers_and_hosts"));
	doc.set_attr(row, "title", stencil_i18n::tr!("prefs.phone.computers_and_hosts"));
	if let Some((text, tone)) = chip {
		let chev = doc
			.children(row)
			.iter()
			.copied()
			.find(|&n| doc.has_class(n, "pf-chev"));
		let c = doc.create(Tag::Span);
		doc.append(row, c);
		ui!(patch doc, c => <span class="tn-pf-chip" data-tone={tone}><span class="d"/>{text}</span>);
		doc.insert_before(row, c, chev);
	}
}

/// A list group was built: Connections ends with Pair a computer.
pub(super) fn nav_group(doc: &mut Document, label: &str, items: NodeId) {
	if label != stencil_i18n::tr!("prefs.phone.connections") {
		return;
	}
	let btn = doc.create(Tag::Button);
	doc.append(items, btn);
	ui!(patch doc, btn =>
		<button class="nav-row tn-pf-pair" aria-label={stencil_i18n::tr!("prefs.phone.pair_a_computer")}
			on:click={|doc: &mut Document, _| crate::view::defer(doc, pair)}>
			<i:scan-qr/>
			<span class="pf-txt"><span class="lbl">{stencil_i18n::tr!("prefs.phone.pair_a_computer")}</span><span class="pf-sub">{stencil_i18n::tr!("prefs.phone.scan_the_code_tern_shows_on_your")}</span></span>
			<span class="pf-chev" aria-hidden="true"><i:chev-r/></span>
		</button>
	);
}

/// Pair a computer: the scanner, which reads the code Connect from mobile
/// shows on the computer.
#[cfg_attr(
	wasm,
	expect(
		clippy::needless_pass_by_ref_mut,
		clippy::missing_const_for_fn,
		reason = "an action's signature; native opens the scanner"
	)
)]
fn pair(app: &mut Tern) {
	#[cfg(native)]
	crate::view::scan::open(app);
	#[cfg(wasm)]
	let _ = app;
}

/// Plays what a control's change feels like (the phone only).
pub(super) fn feel(doc: &mut Document, feel: Feel) {
	crate::view::defer(doc, move |app| {
		touch::haptic(app, match feel {
			Feel::Tick => Haptic::Selection,
			Feel::Bound => Haptic::Rigid,
		});
	});
}

/// What the text setting labeled `label` might hold, given `value`: Shell
/// offers the machine's login shells, Start folder the folders in the one
/// typed so far.
pub(super) fn suggest(label: &str, value: &str, local: bool) -> Vec<String> {
	match label {
		label if label == stencil_i18n::tr!("prefs.pages.shell") => {
			#[cfg(native)]
			let listed = std::fs::read_to_string("/etc/shells").unwrap_or_default();
			#[cfg(wasm)]
			let listed = String::new();
			shells(&listed, value)
		},
		label if local && label == stencil_i18n::tr!("prefs.pages.global_start_folder") => {
			crate::view::git::pathpick::suggest_folders(value, &crate::session::home_dir())
		},
		_ => Vec::new(),
	}
}

/// The shells `/etc/shells` (`listed`) names that contain `value`
/// (all of them for an empty one), in its order, without repeats.
fn shells(listed: &str, value: &str) -> Vec<String> {
	let value = value.trim();
	let mut out: Vec<String> = Vec::new();
	for line in listed.lines().map(str::trim) {
		if line.is_empty() || line.starts_with('#') || out.iter().any(|s| s == line) {
			continue;
		}
		if value.is_empty() || line.contains(value) || value.contains(line) {
			out.push(line.to_owned());
		}
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn shell_suggestions_narrow_as_you_type_and_skip_comments() {
		let listed =
			"# List of acceptable shells\n/bin/bash\n/bin/zsh\n\n/usr/local/bin/fish\n/bin/zsh\n";
		assert_eq!(shells(listed, ""), ["/bin/bash", "/bin/zsh", "/usr/local/bin/fish"]);
		assert_eq!(shells(listed, "zs"), ["/bin/zsh"]);
		assert_eq!(shells(listed, "/bin/zsh"), ["/bin/zsh"]);
		assert!(shells(listed, "nu").is_empty());
	}
}
